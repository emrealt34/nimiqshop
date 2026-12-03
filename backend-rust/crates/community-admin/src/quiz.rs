//! Quiz lifecycle (`draft` -> `published` -> `finalized` | `cancelled`),
//! server-side answer grading (structurally never exposing correct answers to
//! participants), time-window validation, and prize claim guards.

use std::collections::HashMap;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;

/// Micro-point scale per correct answer (1,000,000 = 1.000000 point), matching Go `db.QuizPoints`.
pub const QUIZ_MICRO_POINTS_PER_QUESTION: u64 = 1_000_000;

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum QuizError {
    #[error("invalid quiz lifecycle transition from {from:?} to {to:?}")]
    InvalidTransition { from: QuizStatus, to: QuizStatus },
    #[error("quiz time window is invalid: ends_at must be strictly after starts_at")]
    InvalidTimeWindow,
    #[error("quiz must contain at least one question before publishing")]
    EmptyQuestions,
    #[error("public cancellation reason is required (1..=4000 chars)")]
    CancelReasonRequired,
    #[error("quiz is not accepting submissions (phase: {phase:?})")]
    NotLive { phase: QuizPhase },
    #[error("expected {expected} answers, received {got}")]
    AnswerCountMismatch { expected: usize, got: usize },
    #[error("invalid option index {answer} for question {question_index}")]
    InvalidOptionIndex { question_index: usize, answer: i64 },
    #[error("range answer {value} out of bounds [{min}, {max}] for question {question_index}")]
    InvalidRangeValue {
        question_index: usize,
        value: i64,
        min: i64,
        max: i64,
    },
    #[error("quiz must be finalized before claiming a prize")]
    NotFinalized,
    #[error("user is not a winner of this quiz")]
    NotWinner,
    #[error("prize has already been claimed by this winner")]
    PrizeAlreadyClaimed,
    #[error("valid prize delivery email is required")]
    InvalidPrizeEmail,
}

/// Quiz competition lifecycle state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QuizStatus {
    Draft,
    Published,
    Finalized,
    Cancelled,
}

impl QuizStatus {
    /// Strict lifecycle transition table:
    /// `Draft -> Published`, `Published -> Finalized | Cancelled`.
    /// `Finalized` and `Cancelled` are terminal.
    pub fn can_transition_to(self, next: QuizStatus) -> bool {
        matches!(
            (self, next),
            (QuizStatus::Draft, QuizStatus::Published)
                | (QuizStatus::Published, QuizStatus::Finalized)
                | (QuizStatus::Published, QuizStatus::Cancelled)
        )
    }
}

/// Computed participant-facing phase combining lifecycle status and time window.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QuizPhase {
    Draft,
    Scheduled,
    Live,
    Ended,
    Finalized,
    Cancelled,
}

/// Question answer mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QuestionType {
    MultipleChoice,
    Range,
}

/// Internal/admin quiz question — includes the authoritative answer key.
/// Never serialize this directly to participant endpoints; convert via
/// [`QuizQuestion::to_public`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuizQuestion {
    pub id: String,
    pub prompt: String,
    pub question_type: QuestionType,
    pub options: Vec<String>,
    pub min: Option<i64>,
    pub max: Option<i64>,
    pub correct_index: Option<usize>,
    pub correct_value: Option<i64>,
}

impl QuizQuestion {
    /// Projects into a participant-safe DTO that structurally omits all answer keys.
    pub fn to_public(&self) -> PublicQuizQuestion {
        PublicQuizQuestion {
            id: self.id.clone(),
            prompt: self.prompt.clone(),
            question_type: self.question_type,
            options: self.options.clone(),
            min: self.min,
            max: self.max,
        }
    }
}

/// Participant-safe quiz question DTO. Structurally cannot expose `correct_index`
/// or `correct_value`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PublicQuizQuestion {
    pub id: String,
    pub prompt: String,
    pub question_type: QuestionType,
    pub options: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub min: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max: Option<i64>,
}

/// Public competition view safe for participant serialization.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PublicQuizView {
    pub id: String,
    pub title: String,
    pub description: String,
    pub status: QuizStatus,
    pub phase: QuizPhase,
    pub starts_at: DateTime<Utc>,
    pub ends_at: DateTime<Utc>,
    pub question_count: usize,
    pub questions: Vec<PublicQuizQuestion>,
    pub winners: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cancel_reason: Option<String>,
}

/// Server-side graded attempt result (never includes answer keys).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GradeResult {
    pub user_id: String,
    pub participant_handle: String,
    pub correct_count: usize,
    pub total_questions: usize,
    pub score_micro_points: u64,
    pub score: f64,
    pub submitted_at: DateTime<Utc>,
}

/// Receipt emitted after a winner successfully claims their prize.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrizeClaimReceipt {
    pub quiz_id: String,
    pub user_id: String,
    pub email: String,
    pub claimed_at: DateTime<Utc>,
}

/// Authoritative server-side quiz competition entity.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuizCompetition {
    pub id: String,
    pub title: String,
    pub description: String,
    pub status: QuizStatus,
    pub starts_at: DateTime<Utc>,
    pub ends_at: DateTime<Utc>,
    pub questions: Vec<QuizQuestion>,
    pub winner_user_ids: Vec<String>,
    pub decision_note: Option<String>,
    pub cancel_reason: Option<String>,
    pub prize_claims: HashMap<String, PrizeClaimReceipt>,
}

impl QuizCompetition {
    /// Creates a new quiz in `Draft` state after validating its time window.
    pub fn new_draft(
        id: impl Into<String>,
        title: impl Into<String>,
        description: impl Into<String>,
        starts_at: DateTime<Utc>,
        ends_at: DateTime<Utc>,
        questions: Vec<QuizQuestion>,
    ) -> Result<Self, QuizError> {
        validate_time_window(starts_at, ends_at)?;
        Ok(Self {
            id: id.into(),
            title: title.into(),
            description: description.into(),
            status: QuizStatus::Draft,
            starts_at,
            ends_at,
            questions,
            winner_user_ids: Vec::new(),
            decision_note: None,
            cancel_reason: None,
            prize_claims: HashMap::new(),
        })
    }

    /// Computes the current phase for `now`.
    pub fn phase(&self, now: DateTime<Utc>) -> QuizPhase {
        compute_phase(self.status, self.starts_at, self.ends_at, now)
    }

    /// Transitions `Draft -> Published`.
    pub fn publish(&mut self) -> Result<(), QuizError> {
        if !self.status.can_transition_to(QuizStatus::Published) {
            return Err(QuizError::InvalidTransition {
                from: self.status,
                to: QuizStatus::Published,
            });
        }
        validate_time_window(self.starts_at, self.ends_at)?;
        if self.questions.is_empty() {
            return Err(QuizError::EmptyQuestions);
        }
        self.status = QuizStatus::Published;
        Ok(())
    }

    /// Transitions `Published -> Finalized` with chosen winners.
    pub fn finalize(
        &mut self,
        winner_user_ids: Vec<String>,
        decision_note: Option<String>,
    ) -> Result<(), QuizError> {
        if !self.status.can_transition_to(QuizStatus::Finalized) {
            return Err(QuizError::InvalidTransition {
                from: self.status,
                to: QuizStatus::Finalized,
            });
        }
        self.winner_user_ids = winner_user_ids;
        self.decision_note = decision_note;
        self.status = QuizStatus::Finalized;
        Ok(())
    }

    /// Transitions `Published -> Cancelled` with a mandatory public reason.
    pub fn cancel(&mut self, reason: &str) -> Result<(), QuizError> {
        if !self.status.can_transition_to(QuizStatus::Cancelled) {
            return Err(QuizError::InvalidTransition {
                from: self.status,
                to: QuizStatus::Cancelled,
            });
        }
        let trimmed = reason.trim();
        if trimmed.is_empty() || trimmed.chars().count() > 4_000 {
            return Err(QuizError::CancelReasonRequired);
        }
        self.cancel_reason = Some(trimmed.to_string());
        self.status = QuizStatus::Cancelled;
        Ok(())
    }

    /// Returns a participant-safe public view with answer keys stripped and
    /// winner user IDs pseudonymized.
    pub fn public_view(&self, now: DateTime<Utc>) -> PublicQuizView {
        PublicQuizView {
            id: self.id.clone(),
            title: self.title.clone(),
            description: self.description.clone(),
            status: self.status,
            phase: self.phase(now),
            starts_at: self.starts_at,
            ends_at: self.ends_at,
            question_count: self.questions.len(),
            questions: self.questions.iter().map(QuizQuestion::to_public).collect(),
            winners: self
                .winner_user_ids
                .iter()
                .map(|id| participant_handle(id))
                .collect(),
            cancel_reason: self.cancel_reason.clone(),
        }
    }
}

/// Validates that `ends_at > starts_at`.
pub fn validate_time_window(
    starts_at: DateTime<Utc>,
    ends_at: DateTime<Utc>,
) -> Result<(), QuizError> {
    if ends_at <= starts_at {
        return Err(QuizError::InvalidTimeWindow);
    }
    Ok(())
}

/// Computes the participant-facing quiz phase.
pub fn compute_phase(
    status: QuizStatus,
    starts_at: DateTime<Utc>,
    ends_at: DateTime<Utc>,
    now: DateTime<Utc>,
) -> QuizPhase {
    match status {
        QuizStatus::Draft => QuizPhase::Draft,
        QuizStatus::Finalized => QuizPhase::Finalized,
        QuizStatus::Cancelled => QuizPhase::Cancelled,
        QuizStatus::Published => {
            if now < starts_at {
                QuizPhase::Scheduled
            } else if now >= ends_at {
                QuizPhase::Ended
            } else {
                QuizPhase::Live
            }
        }
    }
}

/// Computes a pseudonymized 8-hex-char participant handle (`SHA256("nimiqshop-quiz:" + user_id)`),
/// matching Go `quizParticipant`.
pub fn participant_handle(user_id: &str) -> String {
    if user_id.is_empty() {
        return String::new();
    }
    let mut hasher = Sha256::new();
    hasher.update(b"nimiqshop-quiz:");
    hasher.update(user_id.as_bytes());
    hex::encode(&hasher.finalize()[..4])
}

/// Grades a participant's submitted answers strictly on the server while the
/// quiz is `Live`. Never exposes correct answers.
pub fn grade_attempt(
    quiz: &QuizCompetition,
    user_id: &str,
    answers: &[i64],
    now: DateTime<Utc>,
) -> Result<GradeResult, QuizError> {
    let phase = quiz.phase(now);
    if phase != QuizPhase::Live {
        return Err(QuizError::NotLive { phase });
    }
    if answers.len() != quiz.questions.len() {
        return Err(QuizError::AnswerCountMismatch {
            expected: quiz.questions.len(),
            got: answers.len(),
        });
    }

    let mut correct_count = 0usize;
    let mut total_micro_points = 0u64;

    for (idx, (q, &answer)) in quiz.questions.iter().zip(answers.iter()).enumerate() {
        match q.question_type {
            QuestionType::MultipleChoice => {
                if answer < 0 || (answer as usize) >= q.options.len() {
                    return Err(QuizError::InvalidOptionIndex {
                        question_index: idx,
                        answer: answer,
                    });
                }
                if q.correct_index == Some(answer as usize) {
                    correct_count += 1;
                    total_micro_points =
                        total_micro_points.saturating_add(QUIZ_MICRO_POINTS_PER_QUESTION);
                }
            }
            QuestionType::Range => {
                let min = q.min.unwrap_or(i64::MIN);
                let max = q.max.unwrap_or(i64::MAX);
                if answer < min || answer > max {
                    return Err(QuizError::InvalidRangeValue {
                        question_index: idx,
                        value: answer,
                        min,
                        max,
                    });
                }
                if let Some(target) = q.correct_value {
                    if answer == target {
                        correct_count += 1;
                        total_micro_points =
                            total_micro_points.saturating_add(QUIZ_MICRO_POINTS_PER_QUESTION);
                    } else if max > min {
                        // Partial proximity credit for range questions, strictly < 1.0 point.
                        let span = (max as i128 - min as i128).unsigned_abs();
                        let dist = (answer as i128 - target as i128).unsigned_abs();
                        if span > 0 && dist < span {
                            let ratio_micro = ((span - dist)
                                * u128::from(QUIZ_MICRO_POINTS_PER_QUESTION))
                                / span;
                            total_micro_points = total_micro_points
                                .saturating_add(ratio_micro.min(QUIZ_MICRO_POINTS_PER_QUESTION as u128 - 1) as u64);
                        }
                    }
                }
            }
        }
    }

    Ok(GradeResult {
        user_id: user_id.to_string(),
        participant_handle: participant_handle(user_id),
        correct_count,
        total_questions: quiz.questions.len(),
        score_micro_points: total_micro_points,
        score: total_micro_points as f64 / QUIZ_MICRO_POINTS_PER_QUESTION as f64,
        submitted_at: now,
    })
}

/// Validates and records a winner's prize claim, enforcing:
/// - quiz is `Finalized`
/// - `user_id` is in `winner_user_ids`
/// - winner has not already claimed
/// - delivery email is syntactically valid and `<= 254` chars
pub fn claim_quiz_prize(
    quiz: &mut QuizCompetition,
    user_id: &str,
    email: &str,
    now: DateTime<Utc>,
) -> Result<PrizeClaimReceipt, QuizError> {
    if quiz.status != QuizStatus::Finalized {
        return Err(QuizError::NotFinalized);
    }
    if !quiz.winner_user_ids.iter().any(|w| w == user_id) {
        return Err(QuizError::NotWinner);
    }
    if quiz.prize_claims.contains_key(user_id) {
        return Err(QuizError::PrizeAlreadyClaimed);
    }
    let clean_email = email.trim();
    if !is_valid_email(clean_email) {
        return Err(QuizError::InvalidPrizeEmail);
    }
    let receipt = PrizeClaimReceipt {
        quiz_id: quiz.id.clone(),
        user_id: user_id.to_string(),
        email: clean_email.to_string(),
        claimed_at: now,
    };
    quiz.prize_claims
        .insert(user_id.to_string(), receipt.clone());
    Ok(receipt)
}

fn is_valid_email(email: &str) -> bool {
    if email.is_empty() || email.len() > 254 || email.chars().any(char::is_whitespace) {
        return false;
    }
    let mut parts = email.split('@');
    let Some(local) = parts.next() else {
        return false;
    };
    let Some(domain) = parts.next() else {
        return false;
    };
    if parts.next().is_some() || local.is_empty() || domain.len() < 3 {
        return false;
    }
    domain.contains('.') && !domain.starts_with('.') && !domain.ends_with('.')
}

#[cfg(test)]
mod tests {
    use chrono::Duration;

    use super::*;

    fn sample_quiz(now: DateTime<Utc>) -> QuizCompetition {
        QuizCompetition::new_draft(
            "quiz-1",
            "Nimiq Trivia",
            "Test your Nimiq knowledge",
            now - Duration::minutes(5),
            now + Duration::minutes(30),
            vec![
                QuizQuestion {
                    id: "q1".into(),
                    prompt: "What is 1 NIM in Luna?".into(),
                    question_type: QuestionType::MultipleChoice,
                    options: vec!["1000".into(), "100000".into(), "1000000".into()],
                    min: None,
                    max: None,
                    correct_index: Some(1),
                    correct_value: None,
                },
                QuizQuestion {
                    id: "q2".into(),
                    prompt: "Guess block time in seconds".into(),
                    question_type: QuestionType::Range,
                    options: vec![],
                    min: Some(1),
                    max: Some(10),
                    correct_index: None,
                    correct_value: Some(1),
                },
            ],
        )
        .unwrap()
    }

    #[test]
    fn lifecycle_and_answer_key_redaction() {
        let now = Utc::now();
        let mut quiz = sample_quiz(now);

        // Cannot finalize directly from Draft.
        assert!(matches!(
            quiz.finalize(vec!["u1".into()], None),
            Err(QuizError::InvalidTransition { .. })
        ));

        quiz.publish().unwrap();
        assert_eq!(quiz.phase(now), QuizPhase::Live);

        // Public JSON must NEVER contain correct_index or correct_value.
        let json = serde_json::to_string(&quiz.public_view(now)).unwrap();
        assert!(!json.contains("correct_index"));
        assert!(!json.contains("correct_value"));

        // Grade while live.
        let res = grade_attempt(&quiz, "u1", &[1, 1], now).unwrap();
        assert_eq!(res.correct_count, 2);
        assert_eq!(res.score_micro_points, 2 * QUIZ_MICRO_POINTS_PER_QUESTION);

        // Grading outside window fails.
        assert!(matches!(
            grade_attempt(&quiz, "u1", &[1, 1], now + Duration::hours(1)),
            Err(QuizError::NotLive {
                phase: QuizPhase::Ended
            })
        ));

        // Finalize and test prize claim guard.
        quiz.finalize(vec!["u1".into()], Some("Top score".into()))
            .unwrap();
        assert_eq!(
            claim_quiz_prize(&mut quiz, "u2", "u2@example.com", now).unwrap_err(),
            QuizError::NotWinner
        );
        let receipt = claim_quiz_prize(&mut quiz, "u1", "winner@example.com", now).unwrap();
        assert_eq!(receipt.email, "winner@example.com");
        assert_eq!(
            claim_quiz_prize(&mut quiz, "u1", "winner@example.com", now).unwrap_err(),
            QuizError::PrizeAlreadyClaimed
        );

        // Terminal state rejects cancel.
        assert!(matches!(
            quiz.cancel("too late"),
            Err(QuizError::InvalidTransition { .. })
        ));
    }
}
