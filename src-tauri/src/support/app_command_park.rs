use super::{
    checkout_value, confirmed_hash, contracts, critical_op, guards, identity, input, outcome,
    rows_cap, support_actor, MutationProof, BUSY, EFFECT,
};
use crate::checkout_drafts::{self, ParkCandidate};
use rusqlite::{params, Connection};
use serde_json::{json, Value};

pub(super) struct ParkProof {
    candidate: ParkCandidate,
    slot: Value,
}

impl ParkProof {
    fn read_candidate(
        conn: &Connection,
        scope: &guards::Scope,
        c: &contracts::Command,
        checkout_in_progress: impl FnOnce(&str) -> bool,
    ) -> Result<Self, String> {
        let generation = input(c)["args"]["generation"].as_i64().ok_or(EFFECT)?;
        if rows_cap(c) < 3 {
            return Err(EFFECT.into());
        }
        let candidate =
            checkout_drafts::support_park_candidate(conn, scope, generation, checkout_in_progress)?;
        let slot = checkout_drafts::support_slot(conn, scope).map_err(|_| EFFECT)?;
        if slot["generation"] != generation || slot["checkout_pending"] != true {
            return Err(EFFECT.into());
        }
        Ok(Self { candidate, slot })
    }
}

impl MutationProof for ParkProof {
    fn read(
        conn: &Connection,
        scope: &guards::Scope,
        c: &contracts::Command,
    ) -> Result<Self, String> {
        Self::read_candidate(conn, scope, c, |_| false)
    }

    fn read_for_execution(
        conn: &Connection,
        scope: &guards::Scope,
        c: &contracts::Command,
        db: &crate::db::DbState,
    ) -> Result<Self, String> {
        Self::read_candidate(conn, scope, c, |request| {
            crate::commands::orders::checkout_in_progress(db, request)
        })
    }

    fn checkout_request(&self) -> Option<&str> {
        Some(&self.candidate.request)
    }

    fn digest(&self) -> String {
        confirmed_hash::hash(&json!([self.slot, self.candidate.evidence()]))
    }

    fn effect(&self) -> Value {
        json!({"money_legs":[],"writes":[
            {"table":"checkout_draft_archive_v1","count":1},
            {"table":"checkout_draft_parks_v1","count":1},
            {"table":"checkout_drafts_v1","count":1}],
            "ui":{"action":"checkout_park","generation":self.candidate.generation}})
    }

    fn targets(&self, _: &contracts::Command) -> Value {
        json!({"checkout_generation":self.candidate.generation})
    }

    fn verification(&self, _: &guards::Scope, _: i64) -> Value {
        json!({"checkout":checkout_value(&self.slot),"audit_ref":self.digest(),"application":"unknown"})
    }

    fn mutate(
        &self,
        conn: &Connection,
        _: &guards::Scope,
        c: &contracts::Command,
        _: i64,
        writer: &critical_op::SupportPermit,
    ) -> Result<(), String> {
        if writer.is_cancelled() {
            return Err(BUSY.into());
        }
        let approval = json!({"approvedBy":support_actor(c),"via":"support_founder_confirmed"});
        checkout_drafts::park_in_transaction(conn, &self.candidate, &approval)
            .map(|_| ())
            .map_err(|_| EFFECT.into())
    }
}

pub(super) fn unknown(c: &contracts::Command, intent: &Value, at: i64) -> Value {
    let mut result = outcome(c, "unknown", intent["effect"].clone(), at);
    result["snapshot_ref"] = intent["snapshot_id"].clone();
    result["verification"] = json!({"application":"unknown"});
    result
}

pub(super) fn observe(
    conn: &Connection,
    c: &contracts::Command,
    intent: &Value,
    at: i64,
) -> Option<Value> {
    let scope: guards::Scope = serde_json::from_value(intent["scope"].clone()).ok()?;
    if identity::local(conn).ok()? != scope {
        return None;
    }
    let generation = intent["checkout_generation"].as_i64()?;
    let slot = checkout_drafts::support_slot(conn, &scope).ok()?;
    if slot["generation"] != generation.checked_add(1)? || slot["state"] != "parked" {
        return None;
    }
    let parked: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM checkout_draft_parks_v1 p
            JOIN checkout_draft_archive_v1 a USING(organization_id,branch_id,terminal_id,generation)
            WHERE p.organization_id=?1 AND p.branch_id=?2 AND p.terminal_id=?3 AND p.generation=?4
              AND a.reason='manager_parked'
              AND json_extract(a.draft_json,'$.checkoutRequestId')=p.checkout_request_id
              AND json_extract(p.audit_json,'$.decision')='parked'
              AND json_extract(p.audit_json,'$.approval.approvedBy')=?5
              AND json_extract(p.audit_json,'$.approval.via')='support_founder_confirmed')",
            params![
                scope.organization_id,
                scope.branch_id,
                scope.terminal_id,
                generation,
                support_actor(c)
            ],
            |row| row.get(0),
        )
        .ok()?;
    if !parked {
        return None;
    }
    let mut result = outcome(c, "done", intent["effect"].clone(), at);
    result["snapshot_ref"] = intent["snapshot_id"].clone();
    result["verification"] = json!({"application":"unknown","audit_ref":c.command_id,
        "checkout":checkout_value(&slot),"sync":"not_applicable"});
    Some(result)
}
