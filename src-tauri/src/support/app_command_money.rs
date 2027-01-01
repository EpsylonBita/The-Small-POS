//! Scoped money evidence, typed owner authority and recovery for support steps.
use super::{
    confirmed_hash, contracts, critical_op, delivery, expected_writes, guards, identity, input,
    orders::{self, Order},
    outcome,
    owner::Rehearsal,
    paid_cancel, require_fiscal_inactive, result_for_error, rows_cap, schema, support_actor,
    unknown, MutationProof, BUSY, EFFECT, NOT_PROVEN, UNSUPPORTED,
};
use crate::{
    checkout_drafts, device_admission, money::Cents, order_ownership, payments, refunds, sync_queue,
};
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};

const PAYMENT_PLUGIN: &str = "APP_COMMAND_DENIED: payment_plugin";
const METHOD_AUDIT: &str = "manual_payment_method_correction";
const REFUND_AUDIT: &str = "support.order.refund";
const REFUND_TABLES: &[&str] = &[
    "cash_drawer_sessions",
    "driver_earnings",
    "order_payments",
    "orders",
    "parity_sync_queue",
    "payment_adjustments",
    "recovery_action_log",
];

/// Only this executor can mint approval, after re-reading the approved effect
/// inside its write transaction. Staff IPC still authorizes its own money actions.
pub(crate) struct SupportPaymentApproval<'a> {
    command: &'a contracts::Command,
    conn: &'a Connection,
    rehearsal: Option<&'a Rehearsal<'a>>,
    scope: &'a guards::Scope,
    order: &'a str,
    payment: &'a str,
    drawer: Option<&'a Drawer>,
}

impl SupportPaymentApproval<'_> {
    pub(crate) fn require_target(
        &self,
        conn: &Connection,
        operation: &str,
        order: &str,
        payment: &str,
    ) -> Result<(), String> {
        if !std::ptr::eq(self.conn, conn)
            || conn.is_autocommit()
            || !match input(self.command)["mode"].as_str() {
                Some("preview") if operation == "order.refund" => {
                    self.rehearsal.is_some_and(|scratch| scratch.owns(conn))
                }
                Some("run") => self.rehearsal.is_none(),
                _ => false,
            }
            || input(self.command)["operation"] != operation
            || self.order != order
            || self.payment != payment
            || identity::local(conn)? != *self.scope
        {
            return Err(NOT_PROVEN.into());
        }
        Ok(())
    }

    pub(crate) fn command_id(&self) -> &str {
        &self.command.command_id
    }

    pub(crate) fn scope(&self) -> &guards::Scope {
        self.scope
    }

    pub(crate) fn args(&self) -> &Value {
        &input(self.command)["args"]
    }

    pub(crate) fn drawer(&self) -> Option<(&str, &str)> {
        let drawer = self.drawer?;
        Some((&drawer.id, &drawer.shift))
    }

    pub(crate) fn refund_key(&self) -> Result<String, String> {
        refund_key(self.command)
    }

    pub(crate) fn audit_payload(&self) -> Value {
        audit_payload(self.scope, self.command)
    }
}

fn audit_payload(scope: &guards::Scope, c: &contracts::Command) -> Value {
    json!({"actor":"support","approval_id":support_actor(c),"payload_sha256":c.payload_sha256,
        "organization_id":scope.organization_id,"branch_id":scope.branch_id,"terminal_id":scope.terminal_id})
}

fn refund_key(c: &contracts::Command) -> Result<String, String> {
    let step = input(c);
    Ok(format!(
        "support-refund:{}:{}:{}",
        step["task_id"].as_str().ok_or(NOT_PROVEN)?,
        step["plan_revision"].as_u64().ok_or(NOT_PROVEN)?,
        step["step_index"].as_u64().ok_or(NOT_PROVEN)?,
    ))
}

struct Payment {
    id: String,
    remote: Option<String>,
    method: String,
    status: String,
    origin: String,
    device: String,
    reference: String,
    metadata: Option<String>,
    gross: i64,
    prior_refunds: i64,
    currency: Option<String>,
    sync_state: String,
}

impl Payment {
    fn resolve(conn: &Connection, order: &Order, reference: &str) -> Result<Self, String> {
        let mut stmt = conn
            .prepare(
                "SELECT p.id,p.remote_payment_id,LOWER(TRIM(p.method)),LOWER(TRIM(p.status)),
                 LOWER(TRIM(COALESCE(p.payment_origin,''))),TRIM(COALESCE(p.terminal_device_id,'')),
                 TRIM(COALESCE(p.transaction_ref,'')),p.metadata,
                 COALESCE(p.amount_cents,CAST(ROUND(p.amount*100) AS INTEGER),0),
                 COALESCE((SELECT SUM(COALESCE(a.amount_cents,CAST(ROUND(a.amount*100) AS INTEGER)))
                           FROM payment_adjustments a WHERE a.payment_id=p.id
                           AND a.adjustment_type='refund'),0),
                 NULLIF(TRIM(p.currency),''),p.sync_state
             FROM order_payments p WHERE p.order_id=?1 AND (p.id=?2 OR p.remote_payment_id=?2)
             LIMIT 2",
            )
            .map_err(guards::error)?;
        let rows = stmt
            .query_map(params![order.id, reference], |r| {
                Ok(Self {
                    id: r.get(0)?,
                    remote: r.get(1)?,
                    method: r.get(2)?,
                    status: r.get(3)?,
                    origin: r.get(4)?,
                    device: r.get(5)?,
                    reference: r.get(6)?,
                    metadata: r.get(7)?,
                    gross: r.get(8)?,
                    prior_refunds: r.get(9)?,
                    currency: r.get(10)?,
                    sync_state: r.get(11)?,
                })
            })
            .map_err(guards::error)?;
        let mut rows = rows
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(guards::error)?;
        if rows.len() != 1 {
            return Err(NOT_PROVEN.into());
        }
        Ok(rows.pop().expect("one scoped payment"))
    }

    fn balance(&self) -> Result<i64, String> {
        if self.prior_refunds < 0 || self.gross <= 0 {
            return Err(UNSUPPORTED.into());
        }
        self.gross
            .checked_sub(self.prior_refunds)
            .ok_or_else(|| UNSUPPORTED.into())
    }

    fn currency(&self, conn: &Connection) -> Result<String, String> {
        use crate::fiscal::payload_builder::{
            normalize_currency_code, resolve_store_currency_code,
        };
        match self.currency.as_deref() {
            Some(currency) => normalize_currency_code(currency),
            None => resolve_store_currency_code(conn),
        }
        .ok_or_else(|| UNSUPPORTED.into())
    }

    fn require_non_provider(&self, conn: &Connection, order: &Order) -> Result<(), String> {
        let metadata = match self
            .metadata
            .as_deref()
            .filter(|raw| !raw.trim().is_empty())
        {
            Some(raw) => serde_json::from_str::<Value>(raw).map_err(|_| orders::LIVE_PLUGIN)?,
            None => Value::Null,
        };
        if (!metadata.is_object() && !metadata.is_null())
            || ["plugin", "platform", "order_platform"].iter().any(|key| {
                metadata.get(*key).is_some_and(|value| {
                    !value.is_null()
                        && value
                            .as_str()
                            .is_none_or(|raw| !orders::internal_platform(Some(raw.to_owned())))
                })
            })
            || ["external_plugin_order_id", "externalPluginOrderId"]
                .iter()
                .any(|key| {
                    metadata.get(*key).is_some_and(|value| {
                        !value.is_null() && value.as_str().is_none_or(|raw| !raw.trim().is_empty())
                    })
                })
        {
            return Err(orders::LIVE_PLUGIN.into());
        }
        let ecr_sale: bool = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM ecr_transactions WHERE order_id IN (?1,?2,?3)
               AND LOWER(TRIM(transaction_type))='sale')",
                params![order.id, order.remote, order.request],
                |r| r.get(0),
            )
            .map_err(guards::error)?;
        if ecr_sale
            || payments::ecommerce_holds_payment(conn, &order.id).map_err(|_| PAYMENT_PLUGIN)?
            || payments::ensure_ecommerce_payment_reversal_allowed(conn, &self.id).is_err()
            || payments::payment_is_platform_settlement(conn, &self.id).map_err(|_| UNSUPPORTED)?
            || self.method == "twint"
            || !self.device.is_empty()
            || [
                "payment_provider",
                "paymentProvider",
                "provider_transaction_id",
                "providerTransactionId",
                "card_last_four",
                "cardLastFour",
                "authorization_code",
                "authorizationCode",
                "transactionRef",
            ]
            .iter()
            .any(|key| {
                metadata.get(*key).is_some_and(|value| {
                    !value.is_null() && value.as_str().is_none_or(|raw| !raw.trim().is_empty())
                })
            })
        {
            return Err(PAYMENT_PLUGIN.into());
        }
        // Manual receipt references are local labels, not provider transactions.
        // A reconstructed receipt has to retain its original manual evidence.
        let origin = match self.origin.as_str() {
            "" if self.method == "cash" => "manual",
            "sync_reconstructed" if self.sync_state == "applied" && self.remote.is_some() => {
                metadata["payment_origin"]
                    .as_str()
                    .or_else(|| metadata["paymentOrigin"].as_str())
                    .unwrap_or("")
            }
            origin => origin,
        };
        // The shared classifier recognizes card and cash originals. Non-card
        // manual records use the same evidence rules as cash.
        let check_method = if self.method == "card" {
            "card"
        } else {
            "cash"
        };
        if !crate::manual_order_cancellation::original_is_manual_with_metadata(
            check_method,
            origin,
            &self.device,
            &self.reference,
            (!metadata.is_null())
                .then_some(self.metadata.as_deref())
                .flatten(),
        ) {
            let has_provider_evidence = !self.reference.is_empty()
                || [
                    "provider",
                    "terminal_reference",
                    "terminalReference",
                    "ecr_terminal_reference",
                    "terminal_device_id",
                    "terminalDeviceId",
                    "terminal_processed",
                    "terminalProcessed",
                    "external_transaction_id",
                    "externalTransactionId",
                    "transaction_ref",
                    "platform_held_tender",
                ]
                .iter()
                .any(|key| {
                    metadata.get(*key).is_some_and(|value| {
                        !value.is_null()
                            && value != false
                            && value.as_str().is_none_or(|raw| !raw.trim().is_empty())
                    })
                })
                || matches!(
                    origin,
                    "twint" | "terminal" | "ecr" | "ecommerce" | "platform_settlement"
                );
            return Err(if has_provider_evidence {
                PAYMENT_PLUGIN
            } else {
                orders::LIVE_PLUGIN
            }
            .into());
        }
        Ok(())
    }
}

fn resolve_targets(
    conn: &Connection,
    scope: &guards::Scope,
    c: &contracts::Command,
) -> Result<(Order, Payment), String> {
    let args = &input(c)["args"];
    let order = Order::resolve(conn, scope, args["order_id"].as_str().ok_or(NOT_PROVEN)?)?;
    let payment = Payment::resolve(
        conn,
        &order,
        args["payment_ref"].as_str().ok_or(NOT_PROVEN)?,
    )?;
    Ok((order, payment))
}

pub(super) fn gift_evidence(
    conn: &Connection,
    scope: &guards::Scope,
    order: &Order,
) -> Result<bool, String> {
    let ledger: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM order_payments WHERE order_id IN (?1,?2) AND (
             LOWER(TRIM(method)) IN ('gift_card','gift-card')
             OR LOWER(TRIM(payment_origin))='gift_card'
             OR LOWER(TRIM(transaction_ref)) GLOB 'gift_card:*'
             OR CASE WHEN json_valid(metadata) THEN
                LOWER(json_extract(metadata,'$.provider'))='gift_card'
                OR json_type(metadata,'$.gift_card_id') IS NOT NULL
                OR json_type(metadata,'$.giftCardId') IS NOT NULL END))
         OR EXISTS(SELECT 1 FROM orders WHERE id=?1 AND CASE WHEN json_valid(ghost_metadata)
                THEN json_type(ghost_metadata,'$.gift_card') IS NOT NULL END)",
            params![order.id, order.remote],
            |r| r.get(0),
        )
        .map_err(guards::error)?;
    Ok(ledger || order.has_gift_attempts(conn, scope)?)
}

fn require_manual_card(conn: &Connection, scope: &guards::Scope) -> Result<(), String> {
    let opening_scope = crate::gift_financial_opening::OpeningScope {
        organization_id: scope.organization_id.clone(),
        branch_id: scope.branch_id.clone(),
        terminal_id: scope.terminal_id.clone(),
    };
    if device_admission::last_known_for_scope(conn, device_admission::CARD_TERMINAL, &opening_scope)
        .is_some_and(|mark| !mark.admitted)
    {
        Ok(())
    } else {
        Err(PAYMENT_PLUGIN.into())
    }
}

#[derive(Debug)]
struct Drawer {
    id: String,
    shift: String,
}

fn refund_drawer(
    conn: &Connection,
    scope: &guards::Scope,
    currency: &str,
) -> Result<Drawer, String> {
    let required = "APP_COMMAND_DENIED: refund_drawer_required";
    let drawer = conn.query_row(
        &format!("SELECT d.id,ss.id FROM cash_drawer_sessions d JOIN staff_shifts ss ON ss.id=d.staff_shift_id
            WHERE d.branch_id=?1 AND d.terminal_id=?2 AND ss.branch_id=?1 AND ss.terminal_id=?2
              AND {active} AND d.closed_at IS NULL AND d.cashier_id=ss.staff_id LIMIT 1",
            active=order_ownership::ACTIVE_CASHIER_SHIFT),
        params![scope.branch_id,scope.terminal_id],
        |r| Ok(Drawer { id:r.get(0)?, shift:r.get(1)? }),
    ).optional().map_err(guards::error)?.ok_or(required)?;
    paid_cancel::require_drawer(conn, scope, &drawer.id, &drawer.shift, currency).map_err(
        |error| {
            if error == UNSUPPORTED {
                required.to_string()
            } else {
                error
            }
        },
    )?;
    Ok(drawer)
}

fn retained_cents(conn: &Connection, order: &str) -> Result<i64, String> {
    let counted = payments::counted_financial_payment_sql(conn, "p").map_err(|_| UNSUPPORTED)?;
    conn.query_row(
        &format!("SELECT COALESCE(SUM(MAX(0,
            COALESCE(p.amount_cents,CAST(ROUND(p.amount*100) AS INTEGER),0)
                - COALESCE((SELECT SUM(COALESCE(a.amount_cents,CAST(ROUND(a.amount*100) AS INTEGER)))
                            FROM payment_adjustments a WHERE a.payment_id=p.id AND a.adjustment_type='refund'),0)
            )),0) FROM order_payments p WHERE p.order_id=?1 AND {counted}"),
        [order], |r| r.get(0),
    ).map_err(guards::error)
}

fn money_leg(
    c: &contracts::Command,
    direction: &str,
    cents: i64,
    currency: &str,
    from: &str,
    to: Option<&str>,
) -> Result<Value, String> {
    let payment_ref = input(c)["args"]["payment_ref"].as_str().ok_or(NOT_PROVEN)?;
    let mut leg = json!({"leg_id":format!("{direction}:{payment_ref}"),"direction":direction,
        "payment_ref":payment_ref,"amount_minor":cents,"currency":currency,"tender_from":from});
    if let Some(to) = to {
        leg["tender_to"] = json!(to);
    }
    if cents <= 0 || !delivery::valid_schema(schema("AppCommandMoneyLegSchema"), &leg, 0) {
        return Err(UNSUPPORTED.into());
    }
    Ok(leg)
}

#[derive(Debug)]
enum Operation {
    ChangeMethod {
        to: String,
    },
    Refund {
        amount: i64,
        tender: String,
        drawer: Option<Drawer>,
    },
}

pub(super) struct MoneyProof {
    order: String,
    checkout_request: Option<String>,
    table_refund: bool,
    payment: String,
    method: String,
    balance: i64,
    operation: Operation,
    effect: Value,
    digest: String,
}

impl MutationProof for MoneyProof {
    fn read(
        conn: &Connection,
        scope: &guards::Scope,
        c: &contracts::Command,
    ) -> Result<Self, String> {
        let (order, payment) = resolve_targets(conn, scope, c)?;
        order.require_internal()?;
        let table_refund =
            input(c)["operation"] == "order.refund" && order.is_table(conn, scope)?;
        if table_refund {
            order.require_open_day(conn, scope)?;
            order.require_no_conflict(conn, scope)?;
        } else {
            order.require_open_day_and_no_table(conn, scope)?;
        }
        require_fiscal_inactive(&scope.branch_id)?;
        order.require_no_fiscal_evidence(conn, scope)?;
        if gift_evidence(conn, scope, &order)? {
            return Err(UNSUPPORTED.into());
        }
        order.require_no_held_edit(conn, scope)?;
        if order.checkout_busy(conn, scope)?
            || matches!(
                checkout_drafts::support_slot(conn, scope).map_err(|_| BUSY)?["state"].as_str(),
                Some("active" | "unknown")
            )
        {
            return Err(BUSY.into());
        }
        crate::edit_settlement_recovery::require_original_financial_attempt(conn, &order.id, None)
            .map_err(|_| NOT_PROVEN)?;
        if payments::payment_is_platform_held_set_aside(conn, &payment.id)
            .map_err(|_| UNSUPPORTED)?
        {
            return Err(PAYMENT_PLUGIN.into());
        }
        let order_status = crate::core_helpers::normalize_status_for_storage(&order.status);
        let disallowed_payment: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM payment_adjustments WHERE payment_id=?1 AND adjustment_type<>'refund')",
            [&payment.id], |r| r.get(0),
        ).map_err(guards::error)?;
        if matches!(order_status.as_str(), "cancelled" | "refunded")
            || payment.status != "completed"
            || payments::canonical_return_status(conn, &payment.id)
                .map_err(|_| UNSUPPORTED)?
                .is_some()
            || payments::payment_is_placeholder(conn, &payment.id).map_err(|_| UNSUPPORTED)?
            || crate::payment_review::payment_is_set_aside(conn, &payment.id)
                .map_err(|_| UNSUPPORTED)?
            || disallowed_payment
        {
            return Err(UNSUPPORTED.into());
        }

        let step = input(c);
        let args = &step["args"];
        let change = step["operation"] == "payment.change_method";
        let tender = args[if change { "tender_to" } else { "tender" }]
            .as_str()
            .ok_or(UNSUPPORTED)?;
        if !matches!(tender, "cash" | "card") || (change && tender == payment.method) {
            return Err(UNSUPPORTED.into());
        }
        if tender == "card" || (change && payment.method == "card") {
            if table_refund {
                paid_cancel::require_card_mark(scope, &json!([{"tender_from":"card"}]))?;
            } else {
                require_manual_card(conn, scope)?;
            }
        }
        payment.require_non_provider(conn, &order)?;
        if change && !matches!(payment.method.as_str(), "cash" | "card") {
            return Err(UNSUPPORTED.into());
        }

        // Refuse ownership histories that cannot accept a new money movement.
        let (earnings, frozen): (u64, bool) = conn.query_row(
            "SELECT count(*), COALESCE(MAX(COALESCE(settled,0)<>0 OR COALESCE(is_transferred,0)<>0),0)
             FROM driver_earnings WHERE order_id=?1",
            [&order.id], |r| Ok((r.get(0)?, r.get(1)?)),
        ).map_err(guards::error)?;
        if frozen && (change || tender != "cash") {
            return Err(UNSUPPORTED.into());
        }
        if sync_queue::enqueue_needs_queue_maintenance(conn).map_err(guards::error)? {
            return Err(EFFECT.into());
        }

        let balance = payment.balance()?;
        let currency = payment.currency(conn)?;
        let mut queue_rows = 1;
        let mut writes = Vec::new();
        let mut earning = None;
        let (operation, leg) = if change {
            if earnings > 1
                || payments::order_has_adjustment_or_finalized_payment(conn, &order.id)
                    .map_err(|_| UNSUPPORTED)?
            {
                return Err(UNSUPPORTED.into());
            }
            payments::ensure_driver_earning_sync_is_not_processing(conn, &order.id)
                .map_err(|_| UNSUPPORTED)?;
            payments::ensure_manual_payment_method_edit(conn, &order.id, &payment.id)
                .map_err(|_| UNSUPPORTED)?;
            earning = order_ownership::editable_driver_earning(conn, &order.id)
                .map_err(|_| UNSUPPORTED)?;
            queue_rows += queue_replacements(conn, scope, "payments", &payment.id)?;
            if let Some(earning) = &earning {
                queue_rows += 1 + queue_replacements(conn, scope, "driver_earnings", earning)?;
                writes.push(write("driver_earnings", 1));
            }
            // The tender update, sync upsert and final pending mark each touch the payment.
            writes.extend([write("orders", 2), write("order_payments", 3)]);
            let leg = money_leg(
                c,
                "move",
                payment.gross,
                &currency,
                &payment.method,
                Some(tender),
            )?;
            (Operation::ChangeMethod { to: tender.into() }, leg)
        } else {
            let amount = args["amount_minor"]
                .as_i64()
                .filter(|&v| v > 0)
                .ok_or(EFFECT)?;
            if payment.sync_state != "applied"
                || payment
                    .remote
                    .as_ref()
                    .is_none_or(|id| id.trim().is_empty())
            {
                return Err(UNSUPPORTED.into());
            }
            if amount > balance {
                return Err(EFFECT.into());
            }
            if matches!(order_status.as_str(), "completed" | "delivered")
                && amount >= retained_cents(conn, &order.id)?
            {
                return Err(orders::PAID.into());
            }
            // The owner accepts a decimal amount at its staff boundary. Prove
            // that both ledger and requested values survive that conversion.
            if [payment.gross, amount].iter().any(|&cents| {
                Cents::round_half_even(Cents::new(cents).to_f64_dp2()).as_i64() != cents
            }) {
                return Err(UNSUPPORTED.into());
            }
            let drawer = if tender == "cash"
                && !table_refund
                && refunds::courier_still_holds_order_cash(conn, &order.id, amount)
                    .map_err(|_| NOT_PROVEN)?
            {
                refund_drawer(conn, scope, &currency)?;
                writes.push(write("driver_earnings", 1));
                None
            } else if tender == "cash" {
                writes.push(write("cash_drawer_sessions", 1));
                Some(refund_drawer(conn, scope, &currency)?)
            } else {
                if payment.method == "card" && earnings > 0 {
                    // The refund owner can only debit a live courier's earning.
                    if earnings != 1 {
                        return Err(UNSUPPORTED.into());
                    }
                    earning = order_ownership::editable_driver_earning(conn, &order.id)
                        .map_err(|_| UNSUPPORTED)?;
                    if earning.is_none() {
                        return Err(NOT_PROVEN.into());
                    }
                    writes.push(write("driver_earnings", 1));
                }
                None
            };
            writes.extend([write("orders", 1), write("payment_adjustments", 1)]);
            if amount == balance {
                writes.push(write("order_payments", 1));
            }
            let leg = money_leg(c, "refund", amount, &currency, tender, None)?;
            (
                Operation::Refund {
                    amount,
                    tender: tender.into(),
                    drawer,
                },
                leg,
            )
        };
        writes.extend([
            write("parity_sync_queue", queue_rows),
            write("recovery_action_log", 1),
        ]);
        let effect =
            json!({"money_legs":[leg],"writes":if table_refund { vec![] } else { writes }});
        if !table_refund && expected_writes(&effect)?.1 > rows_cap(c) {
            return Err(EFFECT.into());
        }
        let drawer_id = match &operation {
            Operation::Refund {
                drawer: Some(drawer),
                ..
            } => Some((&drawer.id, &drawer.shift)),
            _ => None,
        };
        // No sync stamps here: the till's own sync must not refuse an approved command.
        let mut proof = json!([
            order.id,
            order.remote,
            order.status,
            order.total,
            payment.id,
            payment.remote,
            payment.method,
            payment.gross,
            balance,
            drawer_id,
            earning,
            effect,
        ]);
        if table_refund {
            let binding: String = conn.query_row(
                "SELECT json_array(table_id,table_number,table_session_id,order_type,ghost_metadata)
                 FROM orders WHERE id=?1", [&order.id], |r| r.get(0),
            ).map_err(guards::error)?;
            let allocation: String = conn.query_row(
                "SELECT json_array(table_session_id,seat_number) FROM order_payments WHERE id=?1",
                [&payment.id], |r| r.get(0),
            ).map_err(guards::error)?;
            proof = json!([
                proof,
                binding,
                allocation,
                payment.metadata,
                retained_cents(conn, &order.id)?
            ]);
        }
        let digest = confirmed_hash::hash(&proof);
        Ok(Self {
            order: order.id,
            checkout_request: order.request,
            table_refund,
            payment: payment.id,
            method: payment.method,
            balance,
            operation,
            effect,
            digest,
        })
    }

    fn checkout_request(&self) -> Option<&str> {
        self.checkout_request.as_deref()
    }

    fn owner_tables(&self) -> Option<&'static [&'static str]> {
        self.table_refund.then_some(REFUND_TABLES)
    }

    fn set_owner_writes(&mut self, writes: Value) {
        self.effect["writes"] = writes;
    }

    fn rehearse(
        &self,
        scratch: &Rehearsal<'_>,
        scope: &guards::Scope,
        c: &contracts::Command,
    ) -> Result<(), String> {
        self.apply_owner(scratch.connection(), scope, c, Some(scratch))
    }

    fn digest(&self) -> String {
        self.digest.clone()
    }

    fn effect(&self) -> Value {
        self.effect.clone()
    }

    fn targets(&self, _: &contracts::Command) -> Value {
        json!({"order_id":self.order,"payment_id":self.payment,"method_before":self.method,"balance_before":self.balance})
    }

    fn verification(&self, _: &guards::Scope, _: i64) -> Value {
        json!({"audit_ref":self.digest})
    }

    fn mutate(
        &self,
        conn: &Connection,
        scope: &guards::Scope,
        c: &contracts::Command,
        _: i64,
        _: &critical_op::SupportPermit,
    ) -> Result<(), String> {
        self.apply_owner(conn, scope, c, None)
    }
}

impl MoneyProof {
    fn apply_owner<'a>(
        &'a self,
        conn: &'a Connection,
        scope: &'a guards::Scope,
        c: &'a contracts::Command,
        rehearsal: Option<&'a Rehearsal<'a>>,
    ) -> Result<(), String> {
        let drawer = match &self.operation {
            Operation::Refund { drawer, .. } => drawer.as_ref(),
            _ => None,
        };
        let approval = SupportPaymentApproval {
            command: c,
            conn,
            rehearsal,
            scope,
            order: &self.order,
            payment: &self.payment,
            drawer,
        };
        match &self.operation {
            Operation::ChangeMethod { to } => {
                payments::update_payment_method_for_payment_with_actor(
                    payments::PaymentMethodContext::Support(conn, &approval),
                    &self.order,
                    Some(&self.payment),
                    to,
                    None,
                )
                .map_err(|_| UNSUPPORTED)?;
            }
            Operation::Refund { amount, tender, .. } => {
                let handler = if tender == "cash" && drawer.is_none() {
                    "driver_shift"
                } else {
                    "cashier_drawer"
                };
                let payload = json!({"paymentId":self.payment,"amount":Cents::new(*amount).to_f64_dp2(),
                    "reason":c.payload["reason"].as_str().ok_or(NOT_PROVEN)?,
                    "refundMethod":tender,"cashHandler":handler,"idempotencyKey":refund_key(c)?});
                let result = refunds::refund_payment_in_connection(
                    conn,
                    refunds::RefundRequest::Support(&payload, &approval),
                )
                .map_err(|_| UNSUPPORTED)?;
                if result["duplicate"] == true {
                    return Err("OUTCOME_UNKNOWN".into());
                }
            }
        }
        Ok(())
    }
}

fn write(table: &str, count: u64) -> Value {
    json!({"table":table,"count":count})
}

fn queue_replacements(
    conn: &Connection,
    scope: &guards::Scope,
    table: &str,
    record: &str,
) -> Result<u64, String> {
    sync_queue::support_count_queue_replacements(conn, table, record, &scope.organization_id)
        .map_err(guards::error)?
        .ok_or_else(|| EFFECT.into())
}

enum RefundEvidence {
    Absent,
    Match(String, String),
    Conflict,
}

fn refund_evidence(
    conn: &Connection,
    order: &Order,
    payment: &Payment,
    c: &contracts::Command,
) -> Result<RefundEvidence, String> {
    let key = refund_key(c)?;
    let args = &input(c)["args"];
    let mut stmt = conn
        .prepare(
            "SELECT id,order_id,payment_id,adjustment_type,refund_method,sync_state,
            COALESCE(amount_cents,CAST(ROUND(amount*100) AS INTEGER),0)
         FROM payment_adjustments WHERE idempotency_key=?1 LIMIT 2",
        )
        .map_err(guards::error)?;
    let mut rows = stmt.query([key]).map_err(guards::error)?;
    let Some(row) = rows.next().map_err(guards::error)? else {
        return Ok(RefundEvidence::Absent);
    };
    let matched = row.get::<_, String>(1).map_err(guards::error)? == order.id
        && row.get::<_, String>(2).map_err(guards::error)? == payment.id
        && row.get::<_, String>(3).map_err(guards::error)? == "refund"
        && row
            .get::<_, Option<String>>(4)
            .map_err(guards::error)?
            .as_deref()
            == args["tender"].as_str()
        && Some(row.get::<_, i64>(6).map_err(guards::error)?) == args["amount_minor"].as_i64();
    let id = row.get(0).map_err(guards::error)?;
    let state = row.get(5).map_err(guards::error)?;
    if !matched || rows.next().map_err(guards::error)?.is_some() {
        Ok(RefundEvidence::Conflict)
    } else {
        Ok(RefundEvidence::Match(id, state))
    }
}

/// Handles a previously committed key before a fresh refund can reach its owner.
pub(super) fn refund_replay(
    conn: &Connection,
    scope: &guards::Scope,
    c: &contracts::Command,
    at: i64,
) -> Result<Option<Value>, String> {
    let (order, payment) = resolve_targets(conn, scope, c)?;
    let (audit, state) = match refund_evidence(conn, &order, &payment, c)? {
        RefundEvidence::Absent => return Ok(None),
        RefundEvidence::Conflict => return Ok(Some(unknown(c, at))),
        RefundEvidence::Match(audit, state) => (audit, state),
    };
    let step = input(c);
    let args = &step["args"];
    let leg = money_leg(
        c,
        "refund",
        args["amount_minor"].as_i64().ok_or(EFFECT)?,
        &payment.currency(conn)?,
        args["tender"].as_str().ok_or(EFFECT)?,
        None,
    )?;
    let effect = json!({"money_legs":[leg],"writes":[]});
    if step["mode"] == "run" && step["money_legs"] != effect["money_legs"] {
        return Err(EFFECT.into());
    }
    let mut result = outcome(
        c,
        if step["mode"] == "run" {
            "done"
        } else {
            "previewed"
        },
        effect,
        at,
    );
    result["verification"] = json!({"application":"applied","sync":sync_label(&state)});
    if uuid::Uuid::parse_str(&audit).is_ok() {
        result["verification"]["audit_ref"] = json!(audit);
    }
    Ok(Some(result))
}

fn sync_label(state: &str) -> &'static str {
    if state == "applied" {
        "acknowledged"
    } else {
        "pending"
    }
}

pub(super) fn observe(
    conn: &Connection,
    c: &contracts::Command,
    intent: &Value,
    at: i64,
) -> Option<Value> {
    let scope: guards::Scope = serde_json::from_value(intent["scope"].clone()).ok()?;
    if identity::local(conn).ok()? != scope || intent["approval_id"] != support_actor(c) {
        return None;
    }
    let (order, payment) = resolve_targets(conn, &scope, c).ok()?;
    if intent["order_id"] != order.id || intent["payment_id"] != payment.id {
        return None;
    }
    let op = input(c)["operation"].as_str()?;
    let action = if op == "order.refund" {
        REFUND_AUDIT
    } else {
        METHOD_AUDIT
    };
    let audit: Option<(String, Option<String>)> = conn
        .query_row(
            "SELECT COALESCE(entity_id,''), CASE WHEN order_id=?2 AND action_id=?3 AND success=1
            AND actor_staff_id IS NULL THEN payload_json END
         FROM recovery_action_log WHERE id=?1",
            params![c.command_id, order.id, action],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()
        .ok()?;
    let has_audit = audit.is_some();
    let parsed_audit = audit.and_then(|(id, raw)| {
        let value: Value = serde_json::from_str(raw.as_deref()?).ok()?;
        (value["support"] == audit_payload(&scope, c)).then_some((id, value))
    });
    let mut result = match op {
        "payment.change_method" => {
            let to = &input(c)["args"]["tender_to"];
            if *to == payment.method
                && parsed_audit.is_some_and(|(id, audit)| {
                    id == payment.id
                        && audit["toMethod"] == *to
                        && audit["fromMethod"] == intent["method_before"]
                })
            {
                let mut result = outcome(c, "done", intent["effect"].clone(), at);
                result["verification"] = json!({"application":"applied","audit_ref":c.command_id,
                    "sync":sync_label(&payment.sync_state)});
                result
            } else if !has_audit && intent["method_before"] == payment.method {
                result_for_error(c, NOT_PROVEN, at)?
            } else {
                unknown(c, at)
            }
        }
        "order.refund" => match refund_evidence(conn, &order, &payment, c).ok()? {
            RefundEvidence::Match(adjustment, state) => {
                let own_audit = parsed_audit.is_some_and(|(id, _)| id == adjustment);
                let mut effect = intent["effect"].clone();
                if !own_audit {
                    effect["writes"] = json!([]);
                }
                let mut result = outcome(c, "done", effect, at);
                result["verification"] = json!({"application":"applied","audit_ref":c.command_id,
                    "sync":sync_label(&state)});
                result
            }
            RefundEvidence::Absent
                if !has_audit && intent["balance_before"].as_i64() == payment.balance().ok() =>
            {
                result_for_error(c, NOT_PROVEN, at)?
            }
            _ => unknown(c, at),
        },
        _ => return None,
    };
    result["snapshot_ref"] = intent["snapshot_id"].clone();
    Some(result)
}
