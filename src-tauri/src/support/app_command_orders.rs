//! Order evidence and owner bindings for Windows support mutations.
use super::{
    clock, confirmed, confirmed_hash, critical_op, guards, identity, input, outcome, rows_cap,
    support_actor, table, MutationProof, BUSY, EFFECT, NOT_PROVEN, UNSUPPORTED,
};
use crate::{commands::orders, db, platforms, print};
use rusqlite::{params, Connection};
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex, OnceLock,
    },
    time::Instant,
};

pub(super) const LIVE_PLUGIN: &str = "APP_COMMAND_DENIED: live_plugin";
pub(super) const PAID: &str = "APP_COMMAND_DENIED: paid_order";
pub(super) const FISCAL: &str = "APP_COMMAND_DENIED: fiscal_document";
const CLOSED_DAY: &str = "APP_COMMAND_DENIED: z";
const TABLE_ORDER: &str = "APP_COMMAND_DENIED: approver_session";
const CANCEL_AUDIT: &str = "support.order.cancel";

pub(super) struct Order {
    pub(super) id: String,
    pub(super) remote: Option<String>,
    pub(super) request: Option<String>,
    pub(super) status: String,
    pub(super) created_at: String,
    pub(super) total: i64,
    is_external: bool,
    has_money_header: bool,
    has_table_binding: bool,
    has_fiscal_header: bool,
}

pub(super) fn internal_platform(field: Option<String>) -> bool {
    field.is_none_or(|raw| {
        raw.trim().is_empty()
            || platforms::normalize_platform_slug(&raw)
                .is_some_and(|slug| platforms::INTERNAL_ORDER_PLATFORMS.contains(&slug.as_str()))
    })
}

impl Order {
    pub(super) fn resolve(
        conn: &Connection,
        scope: &guards::Scope,
        reference: &str,
    ) -> Result<Self, String> {
        let mut stmt = conn.prepare(
            "SELECT id,supabase_id,client_request_id,status,created_at,
                COALESCE(total_amount_cents,CAST(ROUND(total_amount*100) AS INTEGER),0),plugin,
                NULLIF(TRIM(external_plugin_order_id),'') IS NOT NULL,
                CASE WHEN json_valid(ghost_metadata) THEN json_extract(ghost_metadata,'$.food_delivery.platform') END,
                CASE WHEN json_valid(ghost_metadata) THEN json_extract(ghost_metadata,'$.platform') END,
                CASE WHEN NULLIF(TRIM(ghost_metadata),'') IS NULL THEN 0
                     WHEN NOT json_valid(ghost_metadata) THEN 1
                     ELSE json_type(ghost_metadata) NOT IN ('object','null')
                        OR json_type(ghost_metadata,'$._the_small_box_decision') IS NOT NULL
                        OR json_type(ghost_metadata,'$.external_plugin_order_id') IS NOT NULL
                        OR (json_type(ghost_metadata,'$.food_delivery') IS NOT NULL AND
                            COALESCE(json_type(ghost_metadata,'$.food_delivery.platform'),'null') <> 'text')
                        OR COALESCE(json_type(ghost_metadata,'$.food_delivery.platform'),'null') NOT IN ('text','null')
                        OR COALESCE(json_type(ghost_metadata,'$.platform'),'null') NOT IN ('text','null') END
                        OR LOWER(TRIM(COALESCE(order_number,''))) GLOB 'wolt-*'
                        OR LOWER(TRIM(COALESCE(order_number,''))) GLOB 'box-*',
                LOWER(TRIM(COALESCE(payment_status,''))) NOT IN ('pending','unpaid')
                    OR COALESCE(total_amount_cents,CAST(ROUND(total_amount*100) AS INTEGER),0)<=0
                    OR COALESCE(folio_charged,0)<>0
                    OR NULLIF(TRIM(payment_transaction_id),'') IS NOT NULL
                    OR (CASE WHEN json_valid(ghost_metadata) THEN
                         json_type(ghost_metadata,'$.room_charge') IS NOT NULL
                         OR json_type(ghost_metadata,'$.gift_card') IS NOT NULL
                         OR json_type(ghost_metadata,'$.twint') IS NOT NULL ELSE 0 END),
                NULLIF(TRIM(table_session_id),'') IS NOT NULL
                    OR NULLIF(TRIM(table_id),'') IS NOT NULL
                    OR NULLIF(TRIM(table_number),'') IS NOT NULL,
                NULLIF(TRIM(receipt_number),'') IS NOT NULL
                    OR (CASE WHEN json_valid(ghost_metadata) THEN
                        json_type(ghost_metadata,'$.mydata') IS NOT NULL
                        OR json_type(ghost_metadata,'$.mydata_mark') IS NOT NULL
                        OR json_type(ghost_metadata,'$.fiscal_receipt_number') IS NOT NULL
                        OR json_type(ghost_metadata,'$.fiscalReceiptNumber') IS NOT NULL ELSE 0 END)
             FROM orders WHERE organization_id=?1 AND branch_id=?2 AND (id=?3 OR supabase_id=?3)
             LIMIT 2",
        ).map_err(guards::error)?;
        let mut rows = stmt
            .query(params![scope.organization_id, scope.branch_id, reference])
            .map_err(guards::error)?;
        let row = rows.next().map_err(guards::error)?.ok_or(NOT_PROVEN)?;
        let provenance_text = |column| {
            row.get::<_, Option<String>>(column)
                .map(internal_platform)
                .unwrap_or(false)
        };
        let order = Self {
            id: row.get(0).map_err(guards::error)?,
            remote: row.get(1).map_err(guards::error)?,
            request: row.get(2).map_err(guards::error)?,
            status: row.get(3).map_err(guards::error)?,
            created_at: row.get(4).map_err(guards::error)?,
            total: row.get(5).map_err(guards::error)?,
            is_external: row.get::<_, bool>(7).map_err(guards::error)?
                || row.get::<_, bool>(10).map_err(guards::error)?
                || !provenance_text(6)
                || !provenance_text(8)
                || !provenance_text(9),
            has_money_header: row.get(11).map_err(guards::error)?,
            has_table_binding: row.get(12).map_err(guards::error)?,
            has_fiscal_header: row.get(13).map_err(guards::error)?,
        };
        if rows.next().map_err(guards::error)?.is_some() {
            return Err(NOT_PROVEN.into());
        }
        Ok(order)
    }

    pub(super) fn require_internal(&self) -> Result<(), String> {
        if self.is_external {
            return Err(LIVE_PLUGIN.into());
        }
        Ok(())
    }

    /// The sync rewrites `updated_at` on an unchanged order, so the total stands for its content.
    fn cancel_digest(&self) -> String {
        confirmed_hash::hash(&json!([
            self.id,
            self.remote,
            self.created_at,
            self.total,
            self.status,
            "unpaid"
        ]))
    }

    fn returned_digest(
        &self,
        conn: &Connection,
        scope: &guards::Scope,
    ) -> Result<Option<String>, String> {
        if !self.claims_paid(conn)? {
            return Ok(None);
        }
        self.require_open_day_and_no_table(conn, scope)?;
        self.require_no_fiscal_evidence(conn, scope)?;
        self.require_no_held_edit(conn, scope)?;
        if self.checkout_busy(conn, scope)? {
            return Err(BUSY.into());
        }
        let ambiguous: bool = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM orders WHERE supabase_id=?1 AND id<>?1)
              OR EXISTS(SELECT 1 FROM order_payments WHERE order_id=?2 AND order_id<>?1)
              OR EXISTS(SELECT 1 FROM payment_adjustments WHERE order_id=?2 AND order_id<>?1)",
                params![self.id, self.remote],
                |row| row.get(0),
            )
            .map_err(guards::error)?;
        if ambiguous
            || self.status == "cancelled"
            || super::money::gift_evidence(conn, scope, self)?
        {
            return Ok(None);
        }
        let ledger = super::business::evidence_rows(conn,
            "SELECT json_array(p.id,p.remote_payment_id,p.status,p.method,p.amount_cents,
                COALESCE((SELECT SUM(a.amount_cents) FROM payment_adjustments a
                 WHERE a.order_id=p.order_id AND a.payment_id=p.id AND a.adjustment_type IN ('refund','void')),0))
             FROM order_payments p WHERE p.order_id=?1 ORDER BY p.id", [&self.id])?;
        let mut historical = 0;
        for row in &ledger {
            if crate::payments::payment_is_platform_settlement(
                conn,
                row[0].as_str().ok_or(NOT_PROVEN)?,
            )
            .map_err(|_| NOT_PROVEN)?
            {
                return Ok(None);
            }
            match row[2].as_str() {
                Some("failed" | "voided") => {}
                Some("completed" | "refunded")
                    if row[4].as_i64().is_some_and(|cents| cents > 0) && row[4] == row[5] =>
                {
                    historical += 1
                }
                _ => return Ok(None),
            }
        }
        if historical == 0
            || orders::cancel_refusal_code(conn, &self.id)
                .map_err(|_| NOT_PROVEN)?
                .is_some()
            || !crate::staff_cash_returns::plan(conn, &self.id)
                .map_err(|_| NOT_PROVEN)?
                .is_empty()
        {
            return Ok(None);
        }
        Ok(Some(confirmed_hash::hash(&json!([
            self.cancel_digest(),
            "returned",
            ledger,
            super::business::order_evidence(conn, &self.id)?
        ]))))
    }

    fn require_unpaid(&self, conn: &Connection, scope: &guards::Scope) -> Result<(), String> {
        if crate::core_helpers::normalize_status_for_storage(&self.status) == "cancelled" {
            return Err(NOT_PROVEN.into());
        }
        self.require_open_day_and_no_table(conn, scope)?;
        self.require_no_fiscal_evidence(conn, scope)?;
        if self.claims_paid(conn)? {
            return Err(EFFECT.into());
        }
        if self.has_money_header || self.has_money_evidence(conn, scope)? {
            return Err(PAID.into());
        }

        // The staff status owner resolves by local OR remote ID without a scope
        // predicate. A collision with this local ID cannot enter that owner.
        if conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM orders WHERE supabase_id=?1 AND id<>?1)",
                [&self.id],
                |r| r.get(0),
            )
            .map_err(guards::error)?
        {
            return Err(NOT_PROVEN.into());
        }

        self.require_no_held_edit(conn, scope)?;
        if self.checkout_busy(conn, scope)? {
            return Err(BUSY.into());
        }
        if !crate::core_helpers::can_transition_locally(&self.status, "cancelled") {
            return Err(NOT_PROVEN.into());
        }
        Ok(())
    }

    pub(super) fn require_open_day_and_no_table(
        &self,
        conn: &Connection,
        scope: &guards::Scope,
    ) -> Result<(), String> {
        self.require_open_day(conn, scope)?;
        if self.is_table(conn, scope)? {
            return Err(TABLE_ORDER.into());
        }
        Ok(())
    }

    pub(super) fn require_open_day(
        &self,
        conn: &Connection,
        scope: &guards::Scope,
    ) -> Result<(), String> {
        if crate::support::confirmed_payment_receipt::order_day_closed(
            conn,
            &scope.branch_id,
            &self.created_at,
            &self.created_at,
        )? || conn
            .query_row("SELECT julianday(?1) IS NULL", [&self.created_at], |r| {
                r.get(0)
            })
            .map_err(guards::error)?
        {
            return Err(CLOSED_DAY.into());
        }
        Ok(())
    }

    pub(super) fn is_table(
        &self,
        conn: &Connection,
        scope: &guards::Scope,
    ) -> Result<bool, String> {
        Ok(self.has_table_binding
            || crate::table_session_cache::has_order_history(
                conn,
                &self.id,
                self.remote.as_deref(),
                Some(&scope.organization_id),
                Some(&scope.branch_id),
                None,
            )
            .map_err(|_| NOT_PROVEN)?)
    }

    pub(super) fn require_no_conflict(
        &self,
        conn: &Connection,
        scope: &guards::Scope,
    ) -> Result<(), String> {
        let conflict: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM parity_sync_queue q WHERE organization_id=?1
                AND status='conflict' AND ((table_name='orders' AND record_id IN (?2,?3))
                 OR (table_name='payments' AND record_id IN (SELECT id FROM order_payments WHERE order_id IN (?2,?3)))
                 OR (table_name='payment_adjustments' AND record_id IN (SELECT id FROM payment_adjustments WHERE order_id IN (?2,?3)))))",
            params![scope.organization_id, self.id, self.remote], |r| r.get(0),
        ).map_err(guards::error)?;
        if conflict {
            return Err(TABLE_ORDER.into());
        }
        Ok(())
    }

    pub(super) fn claims_paid(&self, conn: &Connection) -> Result<bool, String> {
        conn.query_row(
            "SELECT LOWER(TRIM(COALESCE(payment_status,''))) IN ('paid','completed','partial','partially_paid')
                OR EXISTS(SELECT 1 FROM order_payments WHERE order_id IN (?1,?2)
                 AND LOWER(TRIM(COALESCE(status,''))) IN ('completed','refunded'))
             FROM orders WHERE id=?1",
            params![self.id, self.remote], |r| r.get(0),
        ).map_err(guards::error)
    }

    pub(super) fn require_no_fiscal_evidence(
        &self,
        conn: &Connection,
        scope: &guards::Scope,
    ) -> Result<(), String> {
        if self.has_fiscal_header || self.has_fiscal_evidence(conn, scope)? {
            return Err(FISCAL.into());
        }
        Ok(())
    }

    pub(super) fn require_no_held_edit(
        &self,
        conn: &Connection,
        scope: &guards::Scope,
    ) -> Result<(), String> {
        if table(conn, "edit_settlement_attempts_v1")? && conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM edit_settlement_attempts_v1 WHERE organization_id=?1
              AND branch_id=?2 AND order_id IN (?3,?4) AND state IN ('prepared','refused'))",
            params![scope.organization_id,scope.branch_id,self.id,self.remote], |r| r.get(0),
        ).map_err(guards::error)? {
            return Err(NOT_PROVEN.into());
        }
        Ok(())
    }

    fn has_fiscal_evidence(
        &self,
        conn: &Connection,
        scope: &guards::Scope,
    ) -> Result<bool, String> {
        conn.query_row(
            &format!("SELECT EXISTS(SELECT 1 FROM gift_card_fiscal_operations
                WHERE organization_id=?3 AND branch_id=?4 AND local_order_id IN (?1,?2))
             OR EXISTS(SELECT 1 FROM ecr_transactions
                WHERE (order_id IN (?1,?2,?5) OR (instr(order_id,':collect-outstanding:')>0
                    AND substr(order_id,1,instr(order_id,':collect-outstanding:')-1) IN (?1,?2,?5)))
                AND NOT {}
                AND (LOWER(TRIM(transaction_type))='fiscal_receipt' OR fiscal_receipt_number IS NOT NULL))
             OR EXISTS(SELECT 1 FROM local_settings WHERE setting_category='fiscal_admission_owed'
                AND setting_key IN (?1,?2))
             OR EXISTS(SELECT 1 FROM parity_sync_queue
                WHERE organization_id=?3 AND record_id IN (?1,?2) AND (
                    module_type='fiscal' OR table_name IN ('fiscal_submission','fiscal_submissions')
                    OR (table_name='orders' AND CASE WHEN json_valid(data) THEN
                        json_type(data,'$.fiscal_receipt_number') NOT IN ('null')
                        OR json_type(data,'$.fiscalReceiptNumber') NOT IN ('null')
                        OR json_type(data,'$.mydata_mark') NOT IN ('null') END)))", crate::commands::ecr::UNSENT_PRINT_SQL),
            params![self.id, self.remote, scope.organization_id, scope.branch_id, self.request],
            |r| r.get(0),
        )
        .map_err(guards::error)
    }

    fn has_money_evidence(&self, conn: &Connection, scope: &guards::Scope) -> Result<bool, String> {
        let has_money: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM order_payments WHERE order_id IN (?1,?2)
               AND (LOWER(TRIM(COALESCE(status,''))) NOT IN ('voided','failed')
                   OR LOWER(TRIM(COALESCE(method,''))) IN ('gift_card','gift-card','twint')
                   OR LOWER(TRIM(COALESCE(payment_origin,''))) IN ('gift_card','twint')
                   OR LOWER(TRIM(COALESCE(transaction_ref,''))) GLOB 'twint:*'
                   OR LOWER(TRIM(COALESCE(transaction_ref,''))) GLOB 'gift_card:*'
                   OR (CASE WHEN json_valid(metadata) THEN
                        LOWER(COALESCE(json_extract(metadata,'$.provider'),'')) IN ('gift_card','twint')
                        OR json_type(metadata,'$.gift_card_id') IS NOT NULL ELSE 0 END)))
             OR EXISTS(SELECT 1 FROM payment_adjustments WHERE order_id IN (?1,?2))
             OR EXISTS(SELECT 1 FROM driver_earnings WHERE order_id IN (?1,?2))
             OR EXISTS(SELECT 1 FROM ecr_transactions WHERE order_id IN (?1,?2,?3)
                 AND LOWER(TRIM(transaction_type))='sale')
             OR EXISTS(SELECT 1 FROM local_settings WHERE setting_category=?4 AND
                 CASE WHEN json_valid(setting_value) THEN json_extract(setting_value,'$.orderId') END IN (?1,?2,?3))",
            params![self.id,self.remote,self.request,crate::unsaved_payments::UNSAVED_CHARGED_PAYMENT_CATEGORY],
            |r| r.get(0),
        ).map_err(guards::error)?;
        if has_money {
            return Ok(true);
        }
        if self.has_gift_attempts(conn, scope)? {
            return Ok(true);
        }
        let (cash, card, _) =
            crate::order_ownership::get_recorded_order_payment_totals(conn, &self.id)
                .map_err(|_| NOT_PROVEN)?;
        Ok(cash != 0.0 || card != 0.0)
    }

    pub(super) fn has_gift_attempts(
        &self,
        conn: &Connection,
        scope: &guards::Scope,
    ) -> Result<bool, String> {
        for name in ["gift_card_redemption_attempts", "gift_card_return_attempts"] {
            if table(conn, name)?
                && conn
                    .query_row(
                        &format!(
                "SELECT EXISTS(SELECT 1 FROM {name} WHERE organization_id=?1 AND branch_id=?2
                   AND (local_order_id=?3 OR remote_order_id IN (?3,?4)))"),
                        params![scope.organization_id, scope.branch_id, self.id, self.remote],
                        |r| r.get(0),
                    )
                    .map_err(guards::error)?
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    pub(super) fn checkout_busy(
        &self,
        conn: &Connection,
        scope: &guards::Scope,
    ) -> Result<bool, String> {
        if !table(conn, "checkout_drafts_v1")? {
            return Ok(false);
        }
        conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM checkout_drafts_v1 WHERE organization_id=?1
               AND branch_id=?2 AND draft_json IS NOT NULL AND CASE WHEN json_valid(draft_json)
                 THEN json_extract(draft_json,'$.context.editOrderId') IN (?3,?4)
                   OR json_extract(draft_json,'$.submission.orderId') IN (?3,?4)
                   OR json_extract(draft_json,'$.submission.order_id') IN (?3,?4)
                   OR json_extract(draft_json,'$.submission.client_request_id')=?6
                 ELSE terminal_id=?5 END)",
            params![
                scope.organization_id,
                scope.branch_id,
                self.id,
                self.remote,
                scope.terminal_id,
                self.request
            ],
            |r| r.get(0),
        )
        .map_err(guards::error)
    }
}

pub(super) enum OrderProof {
    Cancel {
        order: String,
        digest: String,
        returned: bool,
    },
    Reprint {
        order: String,
        profile: String,
    },
}

impl MutationProof for OrderProof {
    fn read(
        conn: &Connection,
        scope: &guards::Scope,
        c: &super::contracts::Command,
    ) -> Result<Self, String> {
        let step = input(c);
        let order = Order::resolve(
            conn,
            scope,
            step["args"]["order_id"].as_str().ok_or(NOT_PROVEN)?,
        )?;
        order.require_internal()?;
        let proof = match step["operation"].as_str() {
            Some("order.cancel") => {
                super::require_fiscal_inactive(&scope.branch_id)?;
                let returned = order.returned_digest(conn, scope)?;
                if returned.is_none() {
                    order.require_unpaid(conn, scope)?;
                }
                Self::Cancel {
                    returned: returned.is_some(),
                    digest: returned.unwrap_or_else(|| order.cancel_digest()),
                    order: order.id,
                }
            }
            Some("receipt.reprint") => {
                let profile =
                    print::support_receipt_profile(conn, &order.id).map_err(|_| UNSUPPORTED)?;
                Self::Reprint {
                    order: order.id,
                    profile,
                }
            }
            _ => return Err(UNSUPPORTED.into()),
        };
        let minimum_cap = match proof {
            // The print owner creates one job. Its single delivery attempt
            // may also affect one attempt row and one printer lane row.
            Self::Reprint { .. } => 3,
            _ => super::expected_writes(&proof.effect())?.1,
        };
        if minimum_cap > rows_cap(c) {
            return Err(EFFECT.into());
        }
        Ok(proof)
    }

    fn digest(&self) -> String {
        match self {
            Self::Cancel { digest, .. } => digest.clone(),
            Self::Reprint { order, profile } => confirmed_hash::hash(&json!([order, profile])),
        }
    }

    fn effect(&self) -> Value {
        match self {
            Self::Cancel { .. } => json!({"money_legs":[],"writes":[
                {"table":"orders","count":1},{"table":"parity_sync_queue","count":1},
                {"table":"recovery_action_log","count":1}]}),
            Self::Reprint { .. } => {
                json!({"money_legs":[],"writes":[{"table":"print_jobs","count":1}]})
            }
        }
    }

    fn targets(&self, c: &super::contracts::Command) -> Value {
        match self {
            Self::Cancel {
                order, returned, ..
            } => {
                let mut targets = json!({"order_id":order});
                if *returned {
                    targets["payment_state"] = json!("returned");
                }
                targets
            }
            Self::Reprint { order, profile } => {
                json!({"order_id":order,"print_job_id":job_id(c),"printer_profile_id":profile})
            }
        }
    }

    fn verification(&self, _: &guards::Scope, _: i64) -> Value {
        match self {
            Self::Cancel { returned, .. } => json!({"audit_ref":self.digest(),
                "payment_state":if *returned {"returned"} else {"unpaid"}}),
            Self::Reprint { .. } => json!({"audit_ref":self.digest(),"sync":"not_applicable"}),
        }
    }

    fn mutate(
        &self,
        conn: &Connection,
        scope: &guards::Scope,
        c: &super::contracts::Command,
        at: i64,
        _: &critical_op::SupportPermit,
    ) -> Result<(), String> {
        match self {
            Self::Cancel {
                order, returned, ..
            } => cancel(conn, order, scope, c, at, *returned),
            Self::Reprint { order, profile } => print::enqueue_support_order_receipt(
                conn,
                order,
                profile,
                &job_id(c),
                &clock::iso(at),
            )
            .map_err(|_| NOT_PROVEN.into()),
        }
    }
}

fn job_id(c: &super::contracts::Command) -> String {
    c.command_id.to_ascii_lowercase()
}

fn cancel(
    conn: &Connection,
    order: &str,
    scope: &guards::Scope,
    c: &super::contracts::Command,
    at: i64,
    returned: bool,
) -> Result<(), String> {
    let reason = c.payload["reason"].as_str().ok_or(NOT_PROVEN)?;
    let now = clock::iso(at);
    if !matches!(
        orders::apply_order_status_in_connection(conn, order, "cancelled", None, Some(reason), &now)
            .map_err(|_| NOT_PROVEN)?,
        orders::LocalStatusChange::Applied { order_id, .. } if order_id == order
    ) {
        return Err(NOT_PROVEN.into());
    }
    let mut audit = json!({"actor":"support","approval_id":support_actor(c),"payload_sha256":c.payload_sha256,
        "organization_id":scope.organization_id,"branch_id":scope.branch_id,"terminal_id":scope.terminal_id});
    if returned {
        audit["payment_state"] = json!("returned");
    }
    conn.execute(
        "INSERT INTO recovery_action_log(id,action_id,issue_code,entity_type,entity_id,order_id,
          success,payload_json,created_at) VALUES(?1,?2,?2,'orders',?3,?3,1,?4,?5)",
        params![c.command_id, CANCEL_AUDIT, order, audit.to_string(), now],
    )
    .map_err(guards::error)?;
    Ok(())
}

pub(super) fn observe(
    conn: &Connection,
    c: &super::contracts::Command,
    intent: &Value,
    at: i64,
) -> Option<Value> {
    let scope = guards::Scope {
        organization_id: intent["scope"]["organization_id"].as_str()?.into(),
        branch_id: intent["scope"]["branch_id"].as_str()?.into(),
        terminal_id: intent["scope"]["terminal_id"].as_str()?.into(),
    };
    if identity::local(conn).ok()? != scope || intent["approval_id"] != support_actor(c) {
        return None;
    }
    let id = intent["order_id"].as_str()?;
    let mut result = match input(c)["operation"].as_str()? {
        "receipt.reprint" => {
            let job = job_id(c);
            if intent["print_job_id"] != job {
                return None;
            }
            let status = print::observe_support_receipt(conn, id, &job)?;
            let mut data = outcome(c, status, intent["effect"].clone(), at);
            data["verification"] = json!({"audit_ref":job,"sync":"not_applicable",
                "application":if status == "done" { "applied" } else { "unknown" }});
            data
        }
        "order.cancel" => {
            let order = Order::resolve(conn, &scope, id).ok()?;
            if order.id != id {
                return None;
            }
            let audited: bool = conn
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM recovery_action_log WHERE id=?1 AND order_id=?2
                   AND action_id=?3 AND success=1 AND actor_staff_id IS NULL AND
                   json_extract(payload_json,'$.actor')='support' AND
                   json_extract(payload_json,'$.approval_id')=?4 AND
                   json_extract(payload_json,'$.payload_sha256')=?5 AND
                   json_extract(payload_json,'$.organization_id')=?6 AND
                   json_extract(payload_json,'$.branch_id')=?7 AND
                   json_extract(payload_json,'$.terminal_id')=?8
                   AND COALESCE(json_extract(payload_json,'$.payment_state'),'unpaid')=?9)",
                    params![
                        c.command_id,
                        id,
                        CANCEL_AUDIT,
                        support_actor(c),
                        c.payload_sha256,
                        scope.organization_id,
                        scope.branch_id,
                        scope.terminal_id,
                        intent["payment_state"].as_str().unwrap_or("unpaid")
                    ],
                    |r| r.get(0),
                )
                .ok()?;
            if order.status == "cancelled" && audited {
                let mut data = outcome(c, "done", intent["effect"].clone(), at);
                let pending: bool = conn
                    .query_row(
                        "SELECT sync_status <> 'synced' FROM orders WHERE id=?1",
                        [id],
                        |r| r.get(0),
                    )
                    .ok()?;
                data["verification"] = json!({"audit_ref":c.command_id,
                    "payment_state":intent["payment_state"].as_str().unwrap_or("unpaid"),
                    "application":"applied","sync":if pending { "pending" } else { "acknowledged" }});
                data
            } else if !audited
                && OrderProof::read(conn, &scope, c)
                    .ok()
                    .is_some_and(|proof| intent["proof_sha256"] == proof.digest())
                && !conn
                    .query_row(
                        "SELECT EXISTS(SELECT 1 FROM recovery_action_log WHERE id=?1)",
                        [&c.command_id],
                        |r| r.get::<_, bool>(0),
                    )
                    .ok()?
                && order.require_internal().is_ok()
            {
                super::result_for_error(c, NOT_PROVEN, at)?
            } else {
                return None;
            }
        }
        _ => return None,
    };
    result["snapshot_ref"] = intent["snapshot_id"].clone();
    Some(result)
}

// A queued receipt can reach the transport only during the command's
// original authorization. The sticky cancellation survives staff activity
// between queueing and the print worker picking the job up. It keeps no
// `tauri::AppHandle`: one held in a static stops the lib test binary loading.
struct Dispatch {
    command: super::contracts::Command,
    scope: guards::Scope,
    deadline: Instant,
    cancelled: Arc<AtomicBool>,
    _handoff: critical_op::ProcessCancelGuard,
    _watch: confirmed::AuthorityWatch,
}

fn dispatches() -> &'static Mutex<HashMap<String, Arc<Dispatch>>> {
    static DISPATCHES: OnceLock<Mutex<HashMap<String, Arc<Dispatch>>>> = OnceLock::new();
    DISPATCHES.get_or_init(Default::default)
}

pub(super) fn schedule_dispatch(
    app: &tauri::AppHandle,
    c: &super::contracts::Command,
    scope: &guards::Scope,
    deadline: Instant,
    check: &dyn Fn() -> Result<(), String>,
) {
    let cancelled = Arc::new(AtomicBool::new(false));
    let signal = cancelled.clone();
    let job = job_id(c);
    let queued_job = job.clone();
    let Ok(handoff) = critical_op::global().register_process_cancel(move || {
        signal.store(true, Ordering::Release);
        if let Ok(mut jobs) = dispatches().try_lock() {
            jobs.remove(&queued_job);
        }
    }) else {
        return;
    };
    if check().is_err() {
        return;
    }
    let Ok(watch) = confirmed::watch_authority(app, c, cancelled.clone()) else {
        return;
    };
    let Ok(mut jobs) = dispatches().lock() else {
        return;
    };
    jobs.retain(|_, entry| {
        entry.deadline > Instant::now() && !entry.cancelled.load(Ordering::Acquire)
    });
    if handoff.is_cancelled() || cancelled.load(Ordering::Acquire) {
        return;
    }
    jobs.insert(
        job,
        Arc::new(Dispatch {
            command: c.clone(),
            scope: scope.clone(),

            deadline,
            cancelled,
            _handoff: handoff,
            _watch: watch,
        }),
    );
    drop(jobs);
    print::notify_print_queue_changed(app);
    // The ordinary poll will pick up this receipt. A full queue kick
    // could dispatch unrelated staff jobs, including a Z report.
}

pub(crate) struct DispatchGuard {
    dispatch: Arc<Dispatch>,
    _binding: crate::repairs::TerminalBindingLease,
}

impl DispatchGuard {
    pub(crate) fn cancel_token(&self) -> Arc<AtomicBool> {
        self.dispatch.cancelled.clone()
    }

    pub(crate) fn recheck(&self, conn: &Connection, job: &str) -> Option<()> {
        let dispatch = &self.dispatch;
        if dispatch.deadline <= Instant::now()
            || dispatch.cancelled.load(Ordering::Acquire)
            || dispatch._handoff.is_cancelled()
            || identity::local(conn).ok()? != dispatch.scope
        {
            return None;
        }
        let OrderProof::Reprint { order, profile } =
            OrderProof::read(conn, &dispatch.scope, &dispatch.command).ok()?
        else {
            return None;
        };
        let matches: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM print_jobs WHERE id=?1 AND entity_type='order_receipt'
               AND entity_id=?2 AND printer_profile_id=?3 AND
               CASE WHEN json_valid(entity_payload_json) THEN json_extract(entity_payload_json,'$.support_reprint_id') END=id)",
            params![job,order,profile], |r| r.get(0),
        ).ok()?;
        matches.then_some(())
    }

    pub(crate) fn consume(&self, job: &str) {
        if let Ok(mut jobs) = dispatches().lock() {
            jobs.remove(job);
        }
    }
}

pub(crate) fn admit_dispatch(db: &db::DbState, job: &str) -> Option<DispatchGuard> {
    let dispatch = {
        let mut jobs = dispatches().lock().ok()?;
        jobs.retain(|_, entry| {
            entry.deadline > Instant::now() && !entry.cancelled.load(Ordering::Acquire)
        });
        jobs.get(job)?.clone()
    };
    let binding = crate::repairs::acquire_terminal_binding_lease().ok()?;
    let rt = crate::support::session::installed_runtime().ok()?;
    if confirmed::current_authority(&rt, &dispatch.command).is_err() {
        dispatch.cancelled.store(true, Ordering::Release);
        return None;
    }
    let guard = DispatchGuard {
        dispatch,
        _binding: binding,
    };
    let conn = db.conn.try_lock().ok()?;
    guard.recheck(&conn, job)?;
    Some(guard)
}
