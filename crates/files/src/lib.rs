//! Files rail: the Graph drive API behind one seam ([`DriveSend`]), and the capability probe that decides
//! which parts of it the signed-in account may use.

pub mod probe;
pub mod send;
#[cfg(feature = "stub-graph")]
pub mod stub;

pub use probe::{
    Capability, Limit, Outcome, ProbeError, ProbeReport, StopReason, TokenClaims, Verdict,
    claims_from_jwt, render_json, render_markdown, run_read, run_scratch, verdict,
};
pub use send::{
    Auth, DriveBody, DriveRequest, DriveResponse, DriveSend, GRAPH_V1, SendError, SessionSend,
    segment,
};
#[cfg(feature = "stub-graph")]
pub use stub::StubGraph;
