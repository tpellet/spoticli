pub mod error;
pub mod format;
pub mod model;
pub mod query;

pub use error::{CandidateMatch, ErrorCode, ErrorEnvelope, Result, SpotiError};
pub use format::{OutputFormat, render_value};
pub use model::{
    AudioFeatures, Coverage, EnvelopeMeta, ItemKind, NextStep, OccId, OccurrenceRow, ParsedRef,
    PlanDigest, PlaylistRecord, RefKind, ResponseEnvelope, TrackRecord, parse_ref,
};
pub use query::{CompareOp, EvalTri, Expr, Predicate, parse_query};
