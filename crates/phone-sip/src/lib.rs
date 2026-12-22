//! baresip supervision: binary detection, private profile, netstring codec, control-channel
//! protocol, and the supervisor that runs baresip and owns its `ctrl_tcp` connection.

mod binary;
mod control;
mod netstring;
mod profile;
mod protocol;
mod supervisor;

pub use binary::{BaresipBinary, BinaryError, MIN_BARESIP_VERSION, locate, locate_in};
pub use control::{ControlError, Response};
pub use netstring::{NETSTRING_MAX_BYTES, NetstringDecoder, NetstringError, encode};
pub use profile::{
    AccountError, AccountLine, PrivateProfile, ProfileConfig, VOIPMS_CA_PEM, default_audio_module,
    pick_loopback_port, valid_audio_module,
};
pub use protocol::{
    CallId, Command, DtmfDigits, EncodeError, ProtocolError, SipEvent, decode_event,
    encode_command, encode_dial,
};
#[cfg(feature = "fake-baresip")]
pub use supervisor::Timing;
pub use supervisor::{EngineState, Supervisor, SupervisorHandle};
