//! Strict order state machine (`pending` -> `paid` -> `processing` ->
//! `delivered` | `refunded` | `cancelled` | `expired`) with double-fulfillment
//! prevention and step-by-step stage builder (`order_handlers.go`).

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::models::StageInfo;

/// Canonical order lifecycle states.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OrderStatus {
    Pending,
    Paid,
    Processing,
    Delivered,
    Refunded,
    Cancelled,
    Expired,
}

impl OrderStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Paid => "paid",
            Self::Processing => "processing",
            Self::Delivered => "delivered",
            Self::Refunded => "refunded",
            Self::Cancelled => "cancelled",
            Self::Expired => "expired",
        }
    }

    pub const fn is_terminal(self) -> bool {
        matches!(self, Self::Refunded | Self::Cancelled | Self::Expired)
    }

    /// Parses canonical or legacy Go status strings into `OrderStatus`.
    pub fn parse_loose(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "pending" | "created" | "order_creating" | "awaiting_payment" | "payment_detected"
            | "payment_started" => Some(Self::Pending),
            "paid" | "payment_received" | "payment_confirmed" => Some(Self::Paid),
            "processing" | "delivering" => Some(Self::Processing),
            "delivered" | "fulfilled" | "complete" | "completed" => Some(Self::Delivered),
            "refunded" => Some(Self::Refunded),
            "cancelled" | "canceled" => Some(Self::Cancelled),
            "expired" | "failed" => Some(Self::Expired),
            _ => None,
        }
    }
}

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum OrderTransitionError {
    #[error("invalid order state transition from '{from:?}' to '{to:?}'")]
    InvalidTransition { from: OrderStatus, to: OrderStatus },

    #[error("order '{order_id}' is already fulfilled; double-fulfillment rejected")]
    AlreadyFulfilled { order_id: String },

    #[error("order '{order_id}' cannot be fulfilled from state '{status:?}' (must be processing)")]
    NotReadyForFulfillment {
        order_id: String,
        status: OrderStatus,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OrderTransition {
    pub from: OrderStatus,
    pub to: OrderStatus,
    pub at: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OrderStateRecord {
    pub order_id: String,
    pub status: OrderStatus,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub paid_at: Option<DateTime<Utc>>,
    pub delivered_at: Option<DateTime<Utc>>,
    pub fulfillment: Option<serde_json::Value>,
    pub refund: Option<serde_json::Value>,
    pub history: Vec<OrderTransition>,
}

/// Strict order state machine enforcing valid lifecycle transitions and
/// preventing double-fulfillment or resurrection of terminal orders.
#[derive(Debug, Clone)]
pub struct OrderStateMachine {
    record: OrderStateRecord,
}

impl OrderStateMachine {
    /// Creates a new order state machine in `OrderStatus::Pending`.
    pub fn new(order_id: impl Into<String>, now: DateTime<Utc>) -> Self {
        Self {
            record: OrderStateRecord {
                order_id: order_id.into(),
                status: OrderStatus::Pending,
                created_at: now,
                updated_at: now,
                paid_at: None,
                delivered_at: None,
                fulfillment: None,
                refund: None,
                history: Vec::new(),
            },
        }
    }

    /// Rehydrates a state machine from an existing persisted record.
    pub fn from_record(record: OrderStateRecord) -> Self {
        Self { record }
    }

    pub fn record(&self) -> &OrderStateRecord {
        &self.record
    }

    pub fn status(&self) -> OrderStatus {
        self.record.status
    }

    /// Strict allowed transition table:
    /// - `Pending`    -> `Paid` | `Cancelled` | `Expired`
    /// - `Paid`       -> `Processing` | `Refunded`
    /// - `Processing` -> `Delivered` | `Refunded`
    /// - `Delivered`  -> `Refunded`
    /// - `Refunded`   -> (none — terminal)
    /// - `Cancelled`  -> (none — terminal)
    /// - `Expired`    -> (none — terminal)
    pub const fn can_transition(from: OrderStatus, to: OrderStatus) -> bool {
        matches!(
            (from, to),
            (OrderStatus::Pending, OrderStatus::Paid)
                | (OrderStatus::Pending, OrderStatus::Cancelled)
                | (OrderStatus::Pending, OrderStatus::Expired)
                | (OrderStatus::Paid, OrderStatus::Processing)
                | (OrderStatus::Paid, OrderStatus::Refunded)
                | (OrderStatus::Processing, OrderStatus::Delivered)
                | (OrderStatus::Processing, OrderStatus::Refunded)
                | (OrderStatus::Delivered, OrderStatus::Refunded)
        )
    }

    /// Advances the order to `to`, rejecting any invalid or self-transition.
    pub fn transition(
        &mut self,
        to: OrderStatus,
        now: DateTime<Utc>,
        reason: Option<String>,
    ) -> Result<OrderTransition, OrderTransitionError> {
        let from = self.record.status;
        if from == OrderStatus::Delivered && to == OrderStatus::Delivered {
            return Err(OrderTransitionError::AlreadyFulfilled {
                order_id: self.record.order_id.clone(),
            });
        }
        if !Self::can_transition(from, to) {
            return Err(OrderTransitionError::InvalidTransition { from, to });
        }

        self.record.status = to;
        self.record.updated_at = now;
        if to == OrderStatus::Paid && self.record.paid_at.is_none() {
            self.record.paid_at = Some(now);
        }
        if to == OrderStatus::Delivered && self.record.delivered_at.is_none() {
            self.record.delivered_at = Some(now);
        }

        let tr = OrderTransition {
            from,
            to,
            at: now,
            reason,
        };
        self.record.history.push(tr.clone());
        Ok(tr)
    }

    /// Atomically fulfills a `Processing` order with its redemption payload,
    /// strictly rejecting double-fulfillment.
    pub fn fulfill(
        &mut self,
        fulfillment: serde_json::Value,
        now: DateTime<Utc>,
    ) -> Result<OrderTransition, OrderTransitionError> {
        if self.record.status == OrderStatus::Delivered || self.record.fulfillment.is_some() {
            return Err(OrderTransitionError::AlreadyFulfilled {
                order_id: self.record.order_id.clone(),
            });
        }
        if self.record.status != OrderStatus::Processing {
            return Err(OrderTransitionError::NotReadyForFulfillment {
                order_id: self.record.order_id.clone(),
                status: self.record.status,
            });
        }
        let tr = self.transition(OrderStatus::Delivered, now, Some("fulfilled".to_string()))?;
        self.record.fulfillment = Some(fulfillment);
        Ok(tr)
    }

    /// Records a supplier refund on a `Paid`, `Processing`, or `Delivered` order.
    pub fn refund(
        &mut self,
        refund_payload: Option<serde_json::Value>,
        now: DateTime<Utc>,
        reason: Option<String>,
    ) -> Result<OrderTransition, OrderTransitionError> {
        let tr = self.transition(OrderStatus::Refunded, now, reason)?;
        self.record.refund = refund_payload;
        Ok(tr)
    }
}

/// Computes the 4-stage customer-facing fulfillment timeline matching Go `buildOrderStages`.
pub fn build_order_stages(
    status: &str,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
    paid_at: Option<DateTime<Utc>>,
    delivered_at: Option<DateTime<Utc>>,
    site_name: &str,
) -> (Vec<StageInfo>, usize) {
    let site = if site_name.trim().is_empty() {
        "shop.nimiqbase.com"
    } else {
        site_name
    };
    let created_str = created_at.to_rfc3339();
    let updated_str = updated_at.to_rfc3339();

    let mut stages = vec![
        StageInfo {
            id: "order_placed".to_string(),
            title: "Order Created".to_string(),
            description: format!(
                "Your order request was received. You pay the supplier's invoice directly from your own wallet — nothing is reserved or held by {site}."
            ),
            status: "completed".to_string(),
            timestamp: created_str,
        },
        StageInfo {
            id: "payment_settled".to_string(),
            title: "Payment Confirmed".to_string(),
            description: "Wait for Cryptorefills to confirm receipt of the invoice payment."
                .to_string(),
            status: "pending".to_string(),
            timestamp: String::new(),
        },
        StageInfo {
            id: "supplier_processing".to_string(),
            title: "Supplier Processing".to_string(),
            description: "Gift card / top-up is being generated and activated on the supplier network."
                .to_string(),
            status: "pending".to_string(),
            timestamp: String::new(),
        },
        StageInfo {
            id: "delivery_complete".to_string(),
            title: "Delivery Completed".to_string(),
            description: "Gift card code, PIN and usage instructions are ready.".to_string(),
            status: "pending".to_string(),
            timestamp: String::new(),
        },
    ];

    let normalized = status.trim().to_ascii_lowercase();
    let current_stage = match normalized.as_str() {
        "pending" | "created" | "payment_detected" => {
            stages[1].status = "in_progress".to_string();
            stages[1].timestamp = updated_str;
            1
        }
        "paid" | "processing" | "delivering" => {
            stages[1].status = "completed".to_string();
            stages[2].status = "in_progress".to_string();
            2
        }
        "delivered" | "fulfilled" | "complete" => {
            stages[1].status = "completed".to_string();
            stages[2].status = "completed".to_string();
            stages[3].status = "completed".to_string();
            3
        }
        "failed" | "expired" | "cancelled" | "manual_review" => {
            stages[1].status = "failed".to_string();
            stages[2].status = "pending".to_string();
            stages[3].status = "failed".to_string();
            stages[3].title = "Delivery not confirmed".to_string();
            stages[3].description =
                "Check the supplier status and contact support. A refund is not confirmed."
                    .to_string();
            1
        }
        "refunded" => {
            stages[1].status = "completed".to_string();
            stages[2].status = "failed".to_string();
            stages[3].status = "completed".to_string();
            stages[3].title = "Refunded".to_string();
            stages[3].description =
                "The supplier reports that this order was refunded.".to_string();
            stages[3].timestamp = updated_str;
            3
        }
        _ => {
            stages[1].status = "pending".to_string();
            stages[2].status = "pending".to_string();
            1
        }
    };

    if stages[1].status == "completed" {
        stages[1].timestamp = paid_at.map(|t| t.to_rfc3339()).unwrap_or_default();
    }
    if stages[2].status == "completed" || stages[2].status == "in_progress" {
        stages[2].timestamp.clear();
    }
    if matches!(normalized.as_str(), "delivered" | "fulfilled" | "complete") {
        stages[3].timestamp = delivered_at.map(|t| t.to_rfc3339()).unwrap_or_default();
    }

    (stages, current_stage)
}
