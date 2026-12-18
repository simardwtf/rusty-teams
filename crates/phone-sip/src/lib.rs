//! baresip supervision building blocks: binary detection, private profile, netstring codec,
//! control-channel protocol. No networking and no process supervision (Task 13).

mod binary;
mod netstring;
mod profile;
mod protocol;

pub use binary::{BaresipBinary, BinaryError, MIN_BARESIP_VERSION, locate, locate_in};
pub use netstring::{NETSTRING_MAX_BYTES, NetstringDecoder, NetstringError, encode};
pub use profile::{
    AccountError, AccountLine, PrivateProfile, ProfileConfig, VOIPMS_CA_PEM, default_audio_module,
    pick_loopback_port,
};
pub use protocol::{
    CallId, Command, DtmfDigits, EncodeError, ProtocolError, SipEvent, decode_event,
    encode_command, encode_dial,
};
