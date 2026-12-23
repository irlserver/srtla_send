use smallvec::SmallVec;

#[derive(Default)]
pub struct SrtlaIncoming {
    pub forward_to_client: SmallVec<SmallVec<u8, 64>, 1>,
    pub ack_numbers: SmallVec<u32, 4>,
    pub nak_numbers: SmallVec<u32, 8>,
    pub srtla_ack_numbers: SmallVec<u32, 16>,
    pub read_any: bool,
    /// The group handshake moved on, so every uplink has to send what
    /// `SrtlaRegistrationManager::packet_for` returns for it.
    pub registration_due: bool,
    /// The receiver created a new group and has forgotten every uplink.
    pub new_group: bool,
    /// TSBPD receive delay (ms) the far-end SRT listener declared in its
    /// handshake response, when one just crossed this link. Session-scoped
    /// rather than per-link: the shell stores it on the shared config, where the
    /// delay budget in `ConfigSnapshot` picks it up.
    pub negotiated_latency_ms: Option<u16>,
}
