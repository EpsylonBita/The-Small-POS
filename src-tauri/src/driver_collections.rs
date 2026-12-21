//! What a driver's deliveries brought in, each amount once: the checkout slip,
//! the checkout screen and the driver's part of the Z all print these lines.
//!
//! Founder, 20/12/2026. A driver with two cash orders, one card order and nine
//! platform orders paid online had cash twice and card twice on the slip, and
//! only the one card order in the Z. Every card goes in one line and the
//! platform is not named («όλα τα κάρτα σε ένα»), so `card` is the card
//! payments plus the money customers paid a delivery platform online.

use serde::{Deserialize, Serialize};

use crate::money::Cents;

const VERSION: i64 = 1;

/// The payment methods in the order they print.
const TENDERS: [&str; 4] = ["card", "cash", "twint", "other"];

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DriverTender {
    /// One of [`TENDERS`].
    pub tender: String,
    /// Deliveries with money of this method. One paid part in cash and part by
    /// card counts on both lines.
    pub orders: i64,
    pub amount: f64,
    pub amount_cents: i64,
    /// The part of `card` a delivery platform took online. The driver never
    /// held it, so nothing the driver returns is computed from it.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub online_cents: i64,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DriverCancelled {
    pub orders: i64,
    pub amount: f64,
    pub amount_cents: i64,
}

/// `total` is the sum of `tenders`, never of the orders' own totals: after a
/// correction an order's total can differ from the money it brought in.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DriverCollections {
    version: i64,
    pub deliveries: i64,
    pub total: f64,
    pub total_cents: i64,
    pub tenders: Vec<DriverTender>,
    /// Cancelled and refunded deliveries, with their orders' totals.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cancelled: Option<DriverCancelled>,
}

impl Default for DriverCollections {
    fn default() -> Self {
        Self {
            version: VERSION,
            deliveries: 0,
            total: 0.0,
            total_cents: 0,
            tenders: Vec::new(),
            cancelled: None,
        }
    }
}

fn is_zero(cents: &i64) -> bool {
    *cents == 0
}

impl DriverCollections {
    /// Adds money of one payment method. No money adds no line.
    pub fn add(&mut self, tender: &str, orders: i64, cents: i64, online_cents: i64) {
        if cents == 0 {
            return;
        }
        let rank = |name: &str| TENDERS.iter().position(|known| *known == name);
        let index = self
            .tenders
            .iter()
            .position(|line| line.tender == tender)
            .unwrap_or_else(|| {
                let at = self
                    .tenders
                    .iter()
                    .position(|line| rank(&line.tender) > rank(tender))
                    .unwrap_or(self.tenders.len());
                self.tenders.insert(
                    at,
                    DriverTender {
                        tender: tender.to_string(),
                        ..DriverTender::default()
                    },
                );
                at
            });
        let line = &mut self.tenders[index];
        line.orders += orders;
        line.amount_cents += cents;
        line.amount = Cents::new(line.amount_cents).to_f64_dp2();
        line.online_cents += online_cents;
        self.total_cents += cents;
        self.total = Cents::new(self.total_cents).to_f64_dp2();
    }

    pub fn tender_cents(&self, tender: &str) -> i64 {
        self.tenders
            .iter()
            .find(|line| line.tender == tender)
            .map_or(0, |line| line.amount_cents)
    }

    pub fn add_cancelled(&mut self, orders: i64, cents: i64) {
        if orders == 0 {
            return;
        }
        let cancelled = self.cancelled.get_or_insert_with(DriverCancelled::default);
        cancelled.orders += orders;
        cancelled.amount_cents += cents;
        cancelled.amount = Cents::new(cancelled.amount_cents).to_f64_dp2();
    }

    /// Adds another shift's deliveries, for the drivers' total of the Z.
    pub fn merge(&mut self, other: &DriverCollections) {
        self.deliveries += other.deliveries;
        for line in &other.tenders {
            self.add(
                &line.tender,
                line.orders,
                line.amount_cents,
                line.online_cents,
            );
        }
        if let Some(cancelled) = &other.cancelled {
            self.add_cancelled(cancelled.orders, cancelled.amount_cents);
        }
    }

    /// The block of a stored Z. A Z closed before it existed has none, and one
    /// of another version is not guessed at: both print as they were stored.
    pub fn read(value: Option<&serde_json::Value>) -> Option<Self> {
        let block = serde_json::from_value::<Self>(value?.clone()).ok()?;
        (block.version == VERSION).then_some(block)
    }
}

/// The vectors `shared/reports/driver-checkout.ts` is pinned with too.
#[cfg(test)]
pub(crate) fn shared_vectors() -> serde_json::Value {
    serde_json::from_str(include_str!(
        "../../../shared/reports/__fixtures__/driver-checkout-vectors.json"
    ))
    .expect("shared driver checkout vectors")
}

/// One block of the vectors, added up from its own entries.
#[cfg(test)]
pub(crate) fn shared_vector_block(vectors: &serde_json::Value, index: usize) -> DriverCollections {
    let vector = &vectors["blocks"][index];
    let mut collections = DriverCollections {
        deliveries: vector["deliveries"].as_i64().unwrap(),
        ..DriverCollections::default()
    };
    for entry in vector["tenders"].as_array().unwrap() {
        collections.add(
            entry[0].as_str().unwrap(),
            entry[1].as_i64().unwrap(),
            entry[2].as_i64().unwrap(),
            entry[3].as_i64().unwrap(),
        );
    }
    for entry in vector["cancelled"].as_array().unwrap() {
        collections.add_cancelled(entry[0].as_i64().unwrap(), entry[1].as_i64().unwrap());
    }
    collections
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn the_block_matches_the_shared_vectors() {
        let vectors = shared_vectors();
        for (index, vector) in vectors["blocks"].as_array().unwrap().iter().enumerate() {
            assert_eq!(
                Some(shared_vector_block(&vectors, index)),
                DriverCollections::read(Some(&vector["block"])),
                "{}",
                vector["name"]
            );
        }
    }

    /// Two drivers of 19/12/2026: every card in one line, and the part the
    /// platform took is kept beside it for the Z's own checks.
    #[test]
    fn two_drivers_add_up_to_one_line_per_method() {
        let mut first = DriverCollections {
            deliveries: 12,
            ..DriverCollections::default()
        };
        // Added out of order on purpose: the lines keep their print order.
        first.add("cash", 2, 1610, 0);
        first.add("card", 1, 660, 0);
        first.add("card", 9, 10400, 10400);
        first.add("twint", 0, 0, 0);
        assert_eq!(
            serde_json::to_value(&first).unwrap(),
            json!({
                "version": 1, "deliveries": 12, "total": 126.7, "totalCents": 12670,
                "tenders": [
                    {"tender": "card", "orders": 10, "amount": 110.6, "amountCents": 11060,
                     "onlineCents": 10400},
                    {"tender": "cash", "orders": 2, "amount": 16.1, "amountCents": 1610},
                ],
            })
        );

        let mut second = DriverCollections {
            deliveries: 10,
            ..DriverCollections::default()
        };
        second.add("cash", 6, 7110, 0);
        second.add("card", 4, 4700, 4700);
        second.add_cancelled(1, 550);

        let mut day = DriverCollections::default();
        day.merge(&first);
        day.merge(&second);
        assert_eq!((day.deliveries, day.total_cents), (22, 24480));
        assert_eq!(
            day.tenders
                .iter()
                .map(|line| (
                    line.tender.as_str(),
                    line.orders,
                    line.amount_cents,
                    line.online_cents
                ))
                .collect::<Vec<_>>(),
            [("card", 14, 15760, 15100), ("cash", 8, 8720, 0)]
        );
        assert_eq!(
            day.cancelled,
            Some(DriverCancelled {
                orders: 1,
                amount: 5.5,
                amount_cents: 550
            })
        );
    }

    #[test]
    fn a_stored_z_without_the_block_or_of_another_version_is_left_alone() {
        let block = serde_json::to_value(DriverCollections::default()).unwrap();
        assert_eq!(
            DriverCollections::read(Some(&block)),
            Some(DriverCollections::default())
        );
        assert_eq!(DriverCollections::read(None), None);
        assert_eq!(DriverCollections::read(Some(&json!(null))), None);
        let mut later = block;
        later["version"] = json!(2);
        assert_eq!(DriverCollections::read(Some(&later)), None);
    }
}
