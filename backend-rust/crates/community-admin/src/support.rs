//! Support ticket & message validation/sanitization, strict customer ownership
//! checks (anti-IDOR), internal note filtering, and status transition guards.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Maximum subject length in Unicode scalar values (chars).
pub const SUPPORT_SUBJECT_MAX_CHARS: usize = 200;
/// Maximum message length in Unicode scalar values (chars).
pub const SUPPORT_MESSAGE_MAX_CHARS: usize = 5_000;
/// Maximum `order_id` byte length (UUID is 36).
pub const SUPPORT_ORDER_ID_MAX_LEN: usize = 64;
/// Maximum concurrent open/waiting tickets per customer account.
pub const SUPPORT_OPEN_TICKET_MAX: usize = 25;
/// Maximum messages per ticket thread.
pub const SUPPORT_MESSAGE_PER_TICKET_MAX: usize = 500;

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum SupportError {
    #[error("subject is required")]
    EmptySubject,
    #[error("subject must be {max} characters or fewer (got {len})")]
    SubjectTooLong { len: usize, max: usize },
    #[error("message cannot be empty")]
    EmptyMessage,
    #[error("message must be {max} characters or fewer (got {len})")]
    MessageTooLong { len: usize, max: usize },
    #[error("order_id is malformed")]
    InvalidOrderId,
    #[error("open ticket limit reached ({current}/{max})")]
    OpenTicketLimitReached { current: usize, max: usize },
    #[error("ticket message limit reached ({current}/{max})")]
    MessageLimitReached { current: usize, max: usize },
    #[error("access denied: ticket does not belong to this customer")]
    Forbidden,
    #[error("status transition from {from:?} to {to:?} is not allowed for {actor:?}")]
    InvalidStatusTransition {
        from: TicketStatus,
        to: TicketStatus,
        actor: ActorRole,
    },
}

/// Ticket lifecycle status.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TicketStatus {
    Open,
    WaitingUser,
    WaitingAdmin,
    Resolved,
    Closed,
}

/// Caller role for ownership and status transition checks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActorRole {
    Customer,
    Admin,
}

/// Author type of a support message.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SenderKind {
    User,
    Admin,
    /// Staff-only internal note; must never be returned to customers.
    AdminNote,
}

/// Support ticket domain record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SupportTicket {
    pub id: String,
    pub user_id: String,
    pub user_address: String,
    pub order_id: Option<String>,
    pub subject: String,
    pub status: TicketStatus,
    pub message_count: usize,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Support message domain record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SupportMessage {
    pub id: String,
    pub ticket_id: String,
    pub sender_kind: SenderKind,
    pub sender_id: String,
    pub body: String,
    pub created_at: DateTime<Utc>,
}

/// Sanitized and validated input for opening a new support ticket.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ValidatedTicketInput {
    pub subject: String,
    pub message: String,
    pub order_id: Option<String>,
}

/// Sanitizes support text by stripping `<script>`/`<style>` blocks, HTML tags,
/// and non-formatting control characters (preserving `\n` and `\t`), then trimming.
pub fn sanitize_support_text(raw: &str) -> String {
    let no_script = strip_element_block(raw, "script");
    let no_style = strip_element_block(&no_script, "style");
    let no_tags = strip_tags(&no_style);
    let cleaned: String = no_tags
        .chars()
        .filter(|&c| !c.is_control() || c == '\n' || c == '\t')
        .collect();
    cleaned.trim().to_string()
}

/// Validates and sanitizes a new customer support ticket request.
/// Uses Unicode character counts (matching Go `utf8.RuneCountInString`).
pub fn validate_new_ticket(
    raw_subject: &str,
    raw_message: &str,
    raw_order_id: Option<&str>,
    current_open_tickets: usize,
) -> Result<ValidatedTicketInput, SupportError> {
    if current_open_tickets >= SUPPORT_OPEN_TICKET_MAX {
        return Err(SupportError::OpenTicketLimitReached {
            current: current_open_tickets,
            max: SUPPORT_OPEN_TICKET_MAX,
        });
    }

    let subject = sanitize_support_text(raw_subject);
    if subject.is_empty() {
        return Err(SupportError::EmptySubject);
    }
    let subj_len = subject.chars().count();
    if subj_len > SUPPORT_SUBJECT_MAX_CHARS {
        return Err(SupportError::SubjectTooLong {
            len: subj_len,
            max: SUPPORT_SUBJECT_MAX_CHARS,
        });
    }

    let message = sanitize_support_text(raw_message);
    if message.is_empty() {
        return Err(SupportError::EmptyMessage);
    }
    let msg_len = message.chars().count();
    if msg_len > SUPPORT_MESSAGE_MAX_CHARS {
        return Err(SupportError::MessageTooLong {
            len: msg_len,
            max: SUPPORT_MESSAGE_MAX_CHARS,
        });
    }

    let order_id = match raw_order_id.map(str::trim).filter(|s| !s.is_empty()) {
        Some(oid) => {
            if oid.len() > SUPPORT_ORDER_ID_MAX_LEN
                || !oid
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
            {
                return Err(SupportError::InvalidOrderId);
            }
            Some(oid.to_string())
        }
        None => None,
    };

    Ok(ValidatedTicketInput {
        subject,
        message,
        order_id,
    })
}

/// Validates and sanitizes a reply message on an existing ticket.
pub fn validate_message(
    raw_message: &str,
    current_message_count: usize,
) -> Result<String, SupportError> {
    if current_message_count >= SUPPORT_MESSAGE_PER_TICKET_MAX {
        return Err(SupportError::MessageLimitReached {
            current: current_message_count,
            max: SUPPORT_MESSAGE_PER_TICKET_MAX,
        });
    }
    let message = sanitize_support_text(raw_message);
    if message.is_empty() {
        return Err(SupportError::EmptyMessage);
    }
    let msg_len = message.chars().count();
    if msg_len > SUPPORT_MESSAGE_MAX_CHARS {
        return Err(SupportError::MessageTooLong {
            len: msg_len,
            max: SUPPORT_MESSAGE_MAX_CHARS,
        });
    }
    Ok(message)
}

/// Enforces strict customer ownership to prevent IDOR attacks.
/// Admins may access any ticket; customers may only access tickets whose
/// `user_id` matches their authenticated non-empty `requester_user_id`.
pub fn assert_ticket_ownership(
    ticket: &SupportTicket,
    requester_user_id: &str,
    role: ActorRole,
) -> Result<(), SupportError> {
    match role {
        ActorRole::Admin => Ok(()),
        ActorRole::Customer => {
            let req = requester_user_id.trim();
            if req.is_empty() || ticket.user_id != req {
                Err(SupportError::Forbidden)
            } else {
                Ok(())
            }
        }
    }
}

/// Filters support messages for the caller's role, stripping staff-only
/// `SenderKind::AdminNote` entries from customer responses.
pub fn filter_messages_for_role(
    messages: &[SupportMessage],
    role: ActorRole,
) -> Vec<SupportMessage> {
    match role {
        ActorRole::Admin => messages.to_vec(),
        ActorRole::Customer => messages
            .iter()
            .filter(|m| m.sender_kind != SenderKind::AdminNote)
            .cloned()
            .collect(),
    }
}

/// Validates a ticket status transition based on actor role:
/// - `Customer`:
///   - `Open | WaitingUser | WaitingAdmin -> Resolved`
///   - `Resolved -> Open`
///   - All other transitions (including `Closed`, `WaitingUser`, `WaitingAdmin`,
///     or reopening a `Closed` ticket) are rejected.
/// - `Admin`: may transition to any valid `TicketStatus`.
pub fn validate_status_transition(
    current: TicketStatus,
    target: TicketStatus,
    role: ActorRole,
) -> Result<TicketStatus, SupportError> {
    match role {
        ActorRole::Admin => Ok(target),
        ActorRole::Customer => {
            let allowed = matches!(
                (current, target),
                (
                    TicketStatus::Open | TicketStatus::WaitingUser | TicketStatus::WaitingAdmin,
                    TicketStatus::Resolved
                ) | (TicketStatus::Resolved, TicketStatus::Open)
            );
            if allowed {
                Ok(target)
            } else {
                Err(SupportError::InvalidStatusTransition {
                    from: current,
                    to: target,
                    actor: role,
                })
            }
        }
    }
}

fn strip_element_block(input: &str, tag: &str) -> String {
    let lower = input.to_ascii_lowercase();
    let open = format!("<{tag}");
    let close = format!("</{tag}>");
    let mut out = String::with_capacity(input.len());
    let mut idx = 0usize;
    while idx < input.len() {
        if let Some(rel_start) = lower[idx..].find(&open) {
            let start = idx + rel_start;
            out.push_str(&input[idx..start]);
            if let Some(rel_end) = lower[start..].find(&close) {
                idx = start + rel_end + close.len();
            } else {
                break;
            }
        } else {
            out.push_str(&input[idx..]);
            break;
        }
    }
    out
}

fn strip_tags(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut in_tag = false;
    for c in input.chars() {
        match c {
            '<' => in_tag = true,
            '>' if in_tag => in_tag = false,
            _ if !in_tag => out.push(c),
            _ => {}
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_ticket(owner: &str, status: TicketStatus) -> SupportTicket {
        let now = Utc::now();
        SupportTicket {
            id: "tk-1".into(),
            user_id: owner.into(),
            user_address: "NQ08...".into(),
            order_id: Some("ord-1".into()),
            subject: "Order issue".into(),
            status,
            message_count: 1,
            created_at: now,
            updated_at: now,
        }
    }

    #[test]
    fn ownership_prevents_idor() {
        let ticket = sample_ticket("user-alice", TicketStatus::Open);
        assert!(assert_ticket_ownership(&ticket, "user-alice", ActorRole::Customer).is_ok());
        assert_eq!(
            assert_ticket_ownership(&ticket, "user-bob", ActorRole::Customer).unwrap_err(),
            SupportError::Forbidden
        );
        assert_eq!(
            assert_ticket_ownership(&ticket, "", ActorRole::Customer).unwrap_err(),
            SupportError::Forbidden
        );
        assert!(assert_ticket_ownership(&ticket, "admin-1", ActorRole::Admin).is_ok());
    }

    #[test]
    fn status_transition_guards() {
        // Customer can resolve open/waiting tickets and reopen resolved ones.
        assert_eq!(
            validate_status_transition(
                TicketStatus::WaitingUser,
                TicketStatus::Resolved,
                ActorRole::Customer
            )
            .unwrap(),
            TicketStatus::Resolved
        );
        assert_eq!(
            validate_status_transition(
                TicketStatus::Resolved,
                TicketStatus::Open,
                ActorRole::Customer
            )
            .unwrap(),
            TicketStatus::Open
        );
        // Customer cannot close or reopen a closed ticket.
        assert!(matches!(
            validate_status_transition(
                TicketStatus::Open,
                TicketStatus::Closed,
                ActorRole::Customer
            ),
            Err(SupportError::InvalidStatusTransition { .. })
        ));
        assert!(matches!(
            validate_status_transition(
                TicketStatus::Closed,
                TicketStatus::Open,
                ActorRole::Customer
            ),
            Err(SupportError::InvalidStatusTransition { .. })
        ));
        // Admin can close or reopen.
        assert_eq!(
            validate_status_transition(TicketStatus::Closed, TicketStatus::Open, ActorRole::Admin)
                .unwrap(),
            TicketStatus::Open
        );
    }

    #[test]
    fn sanitization_and_internal_note_filtering() {
        let v = validate_new_ticket(
            "  <script>evil()</script>Help with <b>order</b>  ",
            "My gift card\x00 didn't arrive.\nPlease check.",
            Some("ord-123"),
            0,
        )
        .unwrap();
        assert_eq!(v.subject, "Help with order");
        assert_eq!(v.message, "My gift card didn't arrive.\nPlease check.");

        let now = Utc::now();
        let msgs = vec![
            SupportMessage {
                id: "m1".into(),
                ticket_id: "tk-1".into(),
                sender_kind: SenderKind::User,
                sender_id: "u1".into(),
                body: "Hi".into(),
                created_at: now,
            },
            SupportMessage {
                id: "m2".into(),
                ticket_id: "tk-1".into(),
                sender_kind: SenderKind::AdminNote,
                sender_id: "adm".into(),
                body: "Internal fraud check".into(),
                created_at: now,
            },
        ];
        assert_eq!(filter_messages_for_role(&msgs, ActorRole::Customer).len(), 1);
        assert_eq!(filter_messages_for_role(&msgs, ActorRole::Admin).len(), 2);
    }
}
