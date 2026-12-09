use serde::{Deserialize, Serialize};
use thiserror::Error;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum ErrorCode {
    EBadArg,
    EUnknownCmd,
    ENotFound,
    EAmbiguous,
    EAuth,
    EScope,
    EPremiumRequired,
    ERateLimited,
    EQuota,
    EStale,
    ENotEnriched,
    ESnapshotConflict,
    EExpectMismatch,
    EWouldOrphan,
    ELocalUnrepresentable,
    ERestrictedSource,
    EOutcomeUnknown,
    ERunPartial,
    EVerifyFailed,
    ENetwork,
    EInternal,
}

impl ErrorCode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::EBadArg => "E_BAD_ARG",
            Self::EUnknownCmd => "E_UNKNOWN_CMD",
            Self::ENotFound => "E_NOT_FOUND",
            Self::EAmbiguous => "E_AMBIGUOUS",
            Self::EAuth => "E_AUTH",
            Self::EScope => "E_SCOPE",
            Self::EPremiumRequired => "E_PREMIUM_REQUIRED",
            Self::ERateLimited => "E_RATE_LIMITED",
            Self::EQuota => "E_QUOTA",
            Self::EStale => "E_STALE",
            Self::ENotEnriched => "E_NOT_ENRICHED",
            Self::ESnapshotConflict => "E_SNAPSHOT_CONFLICT",
            Self::EExpectMismatch => "E_EXPECT_MISMATCH",
            Self::EWouldOrphan => "E_WOULD_ORPHAN",
            Self::ELocalUnrepresentable => "E_LOCAL_UNREPRESENTABLE",
            Self::ERestrictedSource => "E_RESTRICTED_SOURCE",
            Self::EOutcomeUnknown => "E_OUTCOME_UNKNOWN",
            Self::ERunPartial => "E_RUN_PARTIAL",
            Self::EVerifyFailed => "E_VERIFY_FAILED",
            Self::ENetwork => "E_NETWORK",
            Self::EInternal => "E_INTERNAL",
        }
    }

    pub const fn exit_code(self) -> i32 {
        match self {
            Self::EBadArg | Self::EUnknownCmd => 2,
            Self::ENotFound => 3,
            Self::EAmbiguous => 4,
            Self::EAuth | Self::EScope | Self::EPremiumRequired => 5,
            Self::ERateLimited | Self::EQuota | Self::ENetwork => 6,
            Self::EStale | Self::ENotEnriched | Self::ESnapshotConflict | Self::EExpectMismatch => {
                7
            }
            Self::EWouldOrphan | Self::ELocalUnrepresentable | Self::ERestrictedSource => 8,
            Self::EOutcomeUnknown | Self::ERunPartial | Self::EVerifyFailed => 9,
            Self::EInternal => 1,
        }
    }

    pub const fn retryable(self) -> bool {
        matches!(
            self,
            Self::ERateLimited | Self::ENetwork | Self::EOutcomeUnknown | Self::ERunPartial
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CandidateMatch {
    pub r#ref: String,
    pub name: String,
    pub owner: String,
    pub items: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ErrorEnvelope {
    pub code: String,
    pub exit: i32,
    pub retryable: bool,
    pub msg: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fix: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retry_after_s: Option<u64>,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub examples: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub candidates: Vec<CandidateMatch>,
}

#[derive(Debug, Error)]
#[error("[{code:?}] {message}")]
pub struct SpotiError {
    pub code: ErrorCode,
    pub message: String,
    pub fix: Option<String>,
    pub retry_after_s: Option<u64>,
    pub examples: Vec<String>,
    pub candidates: Vec<CandidateMatch>,
}

impl SpotiError {
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            fix: None,
            retry_after_s: None,
            examples: Vec::new(),
            candidates: Vec::new(),
        }
    }

    #[must_use]
    pub fn with_fix(mut self, fix: impl Into<String>) -> Self {
        self.fix = Some(fix.into());
        self
    }

    #[must_use]
    pub fn with_examples(mut self, examples: Vec<String>) -> Self {
        self.examples = examples;
        self
    }

    #[must_use]
    pub fn with_candidates(mut self, candidates: Vec<CandidateMatch>) -> Self {
        self.candidates = candidates;
        self
    }

    #[must_use]
    pub fn with_retry_after(mut self, secs: u64) -> Self {
        self.retry_after_s = Some(secs);
        self
    }

    pub fn to_envelope(&self) -> ErrorEnvelope {
        ErrorEnvelope {
            code: self.code.as_str().to_owned(),
            exit: self.code.exit_code(),
            retryable: self.code.retryable(),
            msg: self.message.clone(),
            fix: self.fix.clone(),
            retry_after_s: self.retry_after_s,
            examples: self.examples.clone(),
            candidates: self.candidates.clone(),
        }
    }
}

pub type Result<T> = std::result::Result<T, SpotiError>;
