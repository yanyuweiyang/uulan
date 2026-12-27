//! Wire constants. Keep in sync with host/Sources/UulanMac/Proto.swift and PROTOCOL.md.

pub const VERSION: u16 = 2;
pub const MAGIC: u16 = 0x4C53;
pub const MAX_PAYLOAD: usize = 1376;
/// Video bytes per fragment once the viewer asked for small packets (T_SMALL_PACKETS): 1200 bytes
/// of UDP payload, which fits a path with an MTU of 1280.
pub const SMALL_PAYLOAD: usize = 1176;
/// Video bytes per fragment in WAN mode.
pub const TINY_PAYLOAD: usize = 1024;
/// U_VIDEO flags: the frame is a keyframe; its fragments carry SMALL_PAYLOAD bytes each; it is
/// a region packet (`regions`: HEVC 局部更新, only once granted in HelloAck).
pub const VIDEO_F_KEY: u8 = 1 << 0;
pub const VIDEO_F_SMALL: u8 = 1 << 1;
pub const VIDEO_F_REGION: u8 = 1 << 2;
pub const VIDEO_F_TINY: u8 = 1 << 3;
/// H.264 LTR recovery P-frame: clears receiver skip-until-key without flushing the decoder DPB.
pub const VIDEO_F_LTR: u8 = 1 << 4;
pub const AUDIO_F_OPUS: u8 = 1 << 0;

// TCP
pub const T_HELLO: u8 = 0x01;
pub const T_HELLO_ACK: u8 = 0x02;
pub const T_KEY: u8 = 0x03;
pub const T_MOUSE_BUTTON: u8 = 0x04;
pub const T_SCROLL: u8 = 0x05;
/// Scroll flags (trailing u8; older viewers leave it out, older hosts ignore it).
/// Continuous scrolling (trackpad, touch, a wheel already smoothed on the viewer): the host
/// passes it on as it is instead of letting a smoothing tool there (Mos) smooth it again.
pub const SCROLL_F_PRECISE: u8 = 1 << 0;
pub const T_REQUEST_KEYFRAME: u8 = 0x06;
pub const T_CURSOR_SHAPE: u8 = 0x07;
pub const T_CURSOR_SET: u8 = 0x08;
pub const T_RELEASE_ALL: u8 = 0x09;
pub const T_CLIPBOARD: u8 = 0x0A;
/// Host -> client before closing: u8 reason.
pub const T_BYE: u8 = 0x0B;
/// Host -> client: adaptive stream targets (12 B LE).
pub const T_STREAM_TARGETS: u8 = 0x0C;
/// Client -> host: u8 1 = window visible, 0 = minimized (host drops to a low frame rate).
pub const T_VISIBILITY: u8 = 0x0D;
/// Client -> host: u16 w, u16 h = video area of the window in physical pixels.
pub const T_VIEWPORT: u8 = 0x0E;
/// Host -> client: u16 w, u16 h, u32 first frame id at that size.
pub const T_STREAM_SIZE: u8 = 0x0F;
/// Client -> host: u8 PRIVACY_MODE_*. Host -> client: u8 PRIVACY_* after each change (and when
/// the host turns it off itself). Older hosts only know mode 1 and take 2 as off (they answer
/// PRIVACY_OFF); hosts that can't turn their displays off answer PRIVACY_ON (covered instead).
pub const T_PRIVACY: u8 = 0x20;
pub const PRIVACY_MODE_OFF: u8 = 0;
/// Black windows over the host's displays, left out of the capture.
pub const PRIVACY_MODE_COVER: u8 = 1;
/// The host's displays go dark (熄屏): Windows turns them off and streams a virtual display, the
/// Mac blacks them out.
pub const PRIVACY_MODE_DISPLAYS_OFF: u8 = 2;
pub const PRIVACY_OFF: u8 = 0;
pub const PRIVACY_ON: u8 = 1;
pub const PRIVACY_UNSUPPORTED: u8 = 2;
pub const PRIVACY_DISPLAYS_OFF: u8 = 3;
/// Someone at the host turned it off (Ctrl+Alt+P / ⌃⌥P there). Older viewers just untick it.
pub const PRIVACY_OFF_AT_HOST: u8 = 4;
/// Client -> host: please send the files on your clipboard over the file connection.
pub const T_FILE_PULL: u8 = 0x21;
/// Host -> client: u8 1 = the lock screen, sign-in screen or a UAC prompt is up and this host
/// can't capture it (it isn't the system service), 0 = the desktop is back.
pub const T_SECURE_DESKTOP: u8 = 0x22;
/// Host -> client: u8 1 + UTF-8 exe name = the window in front runs as administrator and Windows
/// drops this host's injected input to it (the host isn't elevated, e.g. not the system service);
/// sent again while the viewer keeps trying. u8 0 = input goes through again. Older viewers ignore it.
pub const T_INPUT_BLOCKED: u8 = 0x23;
/// Host -> client, right before the host ends the session because something went wrong on its
/// side: u8 flags (HOST_ERROR_RETRY: reconnecting may help), then UTF-8 text for the user. Older
/// viewers ignore it and only see the connection close.
pub const T_HOST_ERROR: u8 = 0x24;
pub const HOST_ERROR_RETRY: u8 = 1;
/// Client -> host: picture for the host's privacy screen, sent in chunks over the control TCP
/// stream: u32 total_len (0 = clear, back to black), u32 offset, bytes chunk. Older hosts ignore
/// it.
pub const T_PRIVACY_IMAGE: u8 = 0x25;
/// Max bytes per T_PRIVACY_IMAGE chunk (well under the 1 MiB TCP control message limit).
pub const PRIVACY_IMAGE_CHUNK: usize = 256 * 1024;
/// Host -> client: chroma subsampling changed mid-session (u8 0 = 4:2:0, 1 = 4:4:4), e.g. when the
/// host falls back from 4:4:4 to 4:2:0. Older viewers ignore it.
pub const T_CHROMA: u8 = 0x26;
/// Client -> host: u8 1 = send video in small packets (SMALL_PAYLOAD, VIDEO_F_SMALL) from the next
/// frame on, 2 = tiny packets (TINY_PAYLOAD, VIDEO_F_TINY), 0 = full-size ones again. The viewer asks when full-size packets never get through but
/// small ones do (a VPN or tunnel with a small MTU that drops them without a word). Older hosts
/// ignore it.
pub const T_SMALL_PACKETS: u8 = 0x27;
/// Client -> host: u8 POWER_*; Host -> client: u8 status (0 = ok, 1 = err) + UTF-8 message.
pub const T_POWER_ACTION: u8 = 0x28;
/// Host -> client: u8 frozen (1 = remote input paused by host HUD/hotkey, 0 = active).
pub const T_INPUT_FROZEN: u8 = 0x29;
/// Client -> host (auxiliary popout control connection): u32 parent_token + standard T_HELLO payload.
pub const T_POPOUT_HELLO: u8 = 0x2A;
/// Client -> host: u32 request_id (enumerate visible top-level windows for app handoff).
pub const T_APP_LIST_REQ: u8 = 0x2B;
/// Host -> client: u32 request_id, u8 status (0 = ok, 1 = err), u16 count, entries..., str16 msg.
pub const T_APP_LIST: u8 = 0x2C;
/// Client -> host: u32 operation_id, u8 action (APP_ACTION_*), optional attach payload.
pub const T_APP_HANDOFF: u8 = 0x2D;
/// Host -> client: u32 operation_id, u8 phase (APP_PHASE_*), u8 reason (APP_REASON_*),
/// u8 effective_privacy (PRIVACY_*), str16 title, str16 msg.
pub const T_APP_STATE: u8 = 0x2E;

pub const APP_ACTION_DETACH: u8 = 0;
pub const APP_ACTION_ATTACH: u8 = 1;

pub const APP_ELEV_NORMAL: u8 = 0;
pub const APP_ELEV_ELEVATED: u8 = 1;
pub const APP_ELEV_UNKNOWN: u8 = 2;

pub const APP_F_RESIZABLE: u8 = 1 << 0;

pub const APP_PHASE_DETACHED: u8 = 0;
pub const APP_PHASE_PREPARING: u8 = 1;
pub const APP_PHASE_ATTACHED: u8 = 2;
pub const APP_PHASE_RESTORING: u8 = 3;
pub const APP_PHASE_EXITED: u8 = 4;
pub const APP_PHASE_FAILED: u8 = 5;

pub const APP_REASON_NONE: u8 = 0;
pub const APP_REASON_USER_DETACH: u8 = 1;
pub const APP_REASON_APP_EXITED: u8 = 2;
pub const APP_REASON_HOST_HOTKEY: u8 = 3;
pub const APP_REASON_INVALID_TARGET: u8 = 4;
pub const APP_REASON_ELEVATED_DENIED: u8 = 5;
pub const APP_REASON_DESKTOP_UNAVAILABLE: u8 = 6;
pub const APP_REASON_PRIVACY_FAILED: u8 = 7;
pub const APP_REASON_DISPLAY_SWITCH_FAILED: u8 = 8;
pub const APP_REASON_BUSY_OR_CONFLICT: u8 = 9;
pub const APP_REASON_RESTORE_INCOMPLETE: u8 = 10;

pub const APP_LIST_MAX_ITEMS: usize = 128;
pub const APP_TEXT_MAX_BYTES: usize = 512;
pub const APP_LIST_MAX_PAYLOAD: usize = 256 * 1024;
pub const POWER_LOCK: u8 = 0;
pub const POWER_SLEEP: u8 = 1;
pub const POWER_HIBERNATE: u8 = 2;
pub const POWER_RESTART: u8 = 3;
pub const POWER_SHUTDOWN: u8 = 4;
pub const BYE_REPLACED: u8 = 1;
pub const BYE_CLOSED_ON_HOST: u8 = 2;

/// Display id requesting side-by-side GPU composite of all physical displays on the host.
pub const ALL_DISPLAYS: u32 = u32::MAX;

// Hello flags / granted flags
pub const F_CURSOR_IN_VIDEO: u8 = 1 << 0;
pub const F_AUDIO: u8 = 1 << 1;
pub const F_CLIPBOARD: u8 = 1 << 2;
pub const F_TELEMETRY: u8 = 1 << 3;
/// Copy-paste of files (FILE_BATCH purposes, FILE_PASTE / FILE_LIST / FILE_GET, Clipboard format 1).
/// Asked for together with F_CLIPBOARD; granted by hosts that support it.
pub const F_FILE_CLIP: u8 = 1 << 4;
/// The viewer may browse the host's files and download what it picks (FILE_DIR / FILE_FETCH).
/// Always asked for; granted by hosts that answer them.
pub const F_FILE_BROWSE: u8 = 1 << 5;
/// Bidirectional virtual file clipboard: both sides announce copied files via T_CLIPBOARD format 1
/// and serve FILE_LIST / FILE_GET symmetrically over the file connection.
/// Asked for together with F_CLIPBOARD | F_FILE_CLIP; ignored by older hosts.
pub const F_FILE_CLIP_BIDIR: u8 = 1 << 6;
/// Optional 4:4:4 chroma subsampling (crisper small text & code over LAN); ignored by older hosts.
pub const F_CHROMA_444: u8 = 1 << 7;

/// Clipboard (0x0A) formats.
pub const CLIP_TEXT: u8 = 0;
/// Bidirectional (H -> C under F_FILE_CLIP; C -> H under F_FILE_CLIP_BIDIR): files on the
/// sender's clipboard (ids for FILE_LIST / FILE_GET), see files::ClipFiles. Empty tops = withdraw.
pub const CLIP_FILES: u8 = 1;
/// Both ways, under F_FILE_CLIP_BIDIR: a picture (a screenshot, "Copy image") on the sender's
/// clipboard, as a PNG kept like copied files: the same payload as CLIP_FILES with one entry,
/// fetched over the file connection right away and put on the receiver's clipboard as a picture.
/// Older peers ignore the format.
pub const CLIP_IMAGE: u8 = 2;
/// Bidirectional (under CAP_CLIP_RICH): HTML Format payload (`u32 plain_len + plain_utf8 + html_bytes`).
pub const CLIP_HTML: u8 = 3;
/// Bidirectional (under CAP_CLIP_RICH): Rich Text Format payload (`u32 plain_len + plain_utf8 + rtf_bytes`).
pub const CLIP_RTF: u8 = 4;
pub const CLIP_RICH_MAX_BYTES: usize = 900 * 1024;

// Telemetry / StreamTargets schema & flag bits
/// 2 = schema 1 + u32 pkts_expected_big, u32 pkts_missing_big (frames > BIG_FRAME_PKTS fragments).
pub const TELEMETRY_SCHEMA: u8 = 2;
pub const BIG_FRAME_PKTS: u16 = 48;
pub const STREAM_TARGETS_SCHEMA: u8 = 1;
/// A schema-2 report with a trailing direct-path video receive rate (kbit/s).
pub const TELEM_F_DIRECT_RATE: u8 = 1 << 3;
pub const TELEM_F_CLOCK_VALID: u8 = 1 << 0;
pub const TELEM_F_VSYNC: u8 = 1 << 1;
pub const TELEM_F_TEARING: u8 = 1 << 2;
/// StreamTargets reason: why the host changed its frame rate / bitrate.
pub const REASON_INIT: u8 = 0;
pub const REASON_ENCODE: u8 = 1;
pub const REASON_DECODE: u8 = 2;
pub const REASON_NETWORK: u8 = 3;
pub const REASON_PROBE: u8 = 4;
pub const REASON_ROLLBACK: u8 = 5;
// File connection: a second TCP connection to the control port whose first message is
// FILE_HELLO (u32 session token) instead of T_HELLO. Same framing; both directions carry
// batches independently. See PROTOCOL.md.
pub const FILE_HELLO: u8 = 0x40;
/// u32 batch id, u32 file count, u64 total bytes, str8 label (the first item's name).
pub const FILE_BATCH: u8 = 0x41;
/// u8 kind (0 file, 1 directory), u64 size, u16 len + UTF-8 relative path ('/'-separated).
pub const FILE_BEGIN: u8 = 0x42;
/// Raw bytes of the open file, at most FILE_CHUNK.
pub const FILE_DATA: u8 = 0x43;
/// The open file is complete.
pub const FILE_END: u8 = 0x44;
/// u32 batch id, u8 status (FILE_END_*), then optionally str16 why (status 1: what went wrong).
pub const FILE_BATCH_END: u8 = 0x45;
/// Receiver -> sender: u32 batch id, stop sending it; then optionally u8 reason (FILE_CANCEL_*)
/// and str16 why (reason 0: what went wrong). Old senders read only the batch id.
pub const FILE_CANCEL: u8 = 0x46;
/// UTF-8 text to show the person on the other side (e.g. "nothing copied").
pub const FILE_NOTICE: u8 = 0x47;
/// Client -> host: u32 req, u32 batch id: paste a FILE_FOR_PASTE batch received before once more.
/// Answered with FILE_REQ_FAILED when the host no longer has it (the client then sends it again).
pub const FILE_PASTE: u8 = 0x48;
/// Bidirectional: u32 req, u32 clip id: list the copied files (FILE_LISTING / FILE_REQ_FAILED).
pub const FILE_LIST: u8 = 0x49;
/// Bidirectional: u32 req, u8 flags (bit0: last part), u32 n, n x (u8 kind, u64 size,
/// u64 modified (ms since 1970, 0 unknown), str16 path). Folders come before their contents.
pub const FILE_LISTING: u8 = 0x4A;
/// Bidirectional: u32 req, u32 clip id, u32 index (into the listing; FILE_GET_ALL = every copied
/// item as one FILE_FOR_FETCH batch), u64 offset, optional trailing u64 max_len (0 or absent =
/// until EOF, for single-file stream reads).
pub const FILE_GET: u8 = 0x4B;
/// Bidirectional: u32 req, str16 why: FILE_PASTE / FILE_LIST / FILE_GET / FILE_DIR / FILE_FETCH
/// can't be served.
pub const FILE_REQ_FAILED: u8 = 0x4C;
pub const FILE_GET_ALL: u32 = u32::MAX;
/// Client -> host: u32 req, u8 flags (FILE_DIR_HIDDEN), str16 path ("" = the top level: places
/// and drives / volumes). Answered with FILE_DIR_LIST or FILE_REQ_FAILED.
pub const FILE_DIR: u8 = 0x4D;
/// Host -> client: u32 req, u8 flags (bit0 last part, bit1 has a parent), str16 dir (as listed,
/// "" top level), str16 parent, u32 n, n x (u8 kind (FILE_ENTRY_*), u64 size, u64 modified (ms
/// since 1970, 0 unknown), str16 name, str16 path). Long listings come in several parts.
pub const FILE_DIR_LIST: u8 = 0x4E;
/// Client -> host: u32 req, u16 n, n x str16 path: send these (files, folders) as one batch into
/// the client's Downloads (FILE_FOR_SAVE + u32 req). FILE_REQ_FAILED if it can't.
pub const FILE_FETCH: u8 = 0x4F;
/// Receiver -> sender: u32 batch_id, u64 offset, u32 tail_len, str16 tail_sha256.
pub const FILE_RESUME_REQ: u8 = 0x50;
/// Sender -> receiver: u32 batch_id, u64 accepted_offset.
pub const FILE_RESUME_ACK: u8 = 0x51;
/// Client -> host: u32 req, str16 parent_dir, str16 name.
pub const FILE_MKDIR: u8 = 0x52;
/// Client -> host: u32 req, str16 old_path, str16 new_name.
pub const FILE_RENAME: u8 = 0x53;
/// Client -> host: u32 req, u16 n, n x str16 path.
pub const FILE_DELETE: u8 = 0x54;
/// Host -> client: u32 req, u8 status (0 = ok, 1 = err), str16 msg.
pub const FILE_OP_RES: u8 = 0x55;
/// FILE_DIR flags: list hidden files too.
pub const FILE_DIR_HIDDEN: u8 = 1;
/// FILE_DIR_LIST entry kinds: a file, a folder, a drive / volume, a place (home, Desktop, ...).
pub const FILE_ENTRY_FILE: u8 = 0;
pub const FILE_ENTRY_FOLDER: u8 = 1;
pub const FILE_ENTRY_DRIVE: u8 = 2;
pub const FILE_ENTRY_PLACE: u8 = 3;
/// FILE_BATCH trailer, u8 purpose: into Downloads (+ u32 req when FILE_FETCH asked for it) /
/// staged and pasted on the host / the host's copied files asked for with FILE_GET (+ u32 req) /
/// one file of them, streamed (+ u32 req).
pub const FILE_FOR_SAVE: u8 = 0;
pub const FILE_FOR_PASTE: u8 = 1;
pub const FILE_FOR_FETCH: u8 = 2;
pub const FILE_FOR_STREAM: u8 = 3;
pub const FILE_CHUNK: usize = 256 * 1024;
/// FILE_BATCH_END status: complete / failed on the sending side / cancelled by its user / paused.
pub const FILE_END_OK: u8 = 0;
pub const FILE_END_FAILED: u8 = 1;
pub const FILE_END_CANCELLED: u8 = 2;
pub const FILE_END_PAUSED: u8 = 3;
/// FILE_CANCEL reason: the receiver can't take it (disk full, ...) / its user cancelled / paused for resume.
pub const FILE_CANCEL_ERROR: u8 = 0;
pub const FILE_CANCEL_USER: u8 = 1;
pub const FILE_CANCEL_PAUSE: u8 = 2;

// UDP
pub const U_VIDEO: u8 = 0x10;
pub const U_HELLO: u8 = 0x11;
pub const U_MOUSE_MOVE: u8 = 0x12;
pub const U_NACK: u8 = 0x13;
pub const U_PING: u8 = 0x14;
pub const U_PONG: u8 = 0x15;
pub const U_HEARTBEAT: u8 = 0x16;
pub const U_MOUSE_REL: u8 = 0x17;
pub const U_AUDIO: u8 = 0x18;
pub const U_TELEMETRY: u8 = 0x19;
pub const U_VIDEO_FEC: u8 = 0x1A;
/// Reed-Solomon SIMD parity shard for a video frame (negotiated with `CAP_FEC_RS`).
pub const U_VIDEO_FEC_RS: u8 = 0x1B;

// LAN discovery (UDP, control port + 2)
pub const D_REQUEST: u8 = 0x30;
pub const D_REPLY: u8 = 0x31;
pub const DEFAULT_PORT: u16 = 47800;

/// Host OS, appended after the host name in HelloAck and after the link trailer in discovery
/// replies (absent = macOS, from hosts that predate it).
pub const OS_MAC: u8 = 0;
pub const OS_WINDOWS: u8 = 1;

// Host capabilities: a u32 after the OS byte in HelloAck. The viewer offers a feature when the
// host has its bit, never by asking which OS the host runs. Hosts that predate the field are
// given `legacy_caps(host_os)`.
/// T_PRIVACY mode COVER: windows over the host's screens.
pub const CAP_PRIVACY_COVER: u32 = 1 << 0;
/// T_PRIVACY mode DISPLAYS_OFF: the host's screens go dark.
pub const CAP_PRIVACY_DISPLAYS_OFF: u32 = 1 << 1;
/// DISPLAYS_OFF with the viewer's screen trailer: a virtual display the viewer's size (超级屏).
pub const CAP_SUPER_SCREEN: u32 = 1 << 2;
/// T_PRIVACY_IMAGE: a picture on the cover.
pub const CAP_PRIVACY_IMAGE: u32 = 1 << 3;
/// T_SECURE_DESKTOP: the host says when the lock screen / an elevation prompt is up.
pub const CAP_SECURE_DESKTOP: u32 = 1 << 4;
/// T_SMALL_PACKETS.
pub const CAP_SMALL_PACKETS: u32 = 1 << 5;
/// T_FILE_PULL: fetch what is copied on the host.
pub const CAP_FILE_PULL: u32 = 1 << 6;
/// The host streams a virtual display when it has none of its own.
pub const CAP_VIRTUAL_DISPLAY: u32 = 1 << 7;
/// T_INPUT_BLOCKED: the host says when an elevated window ignores injected input.
pub const CAP_INPUT_BLOCKED: u32 = 1 << 8;
/// T_VIEWPORT: the stream follows the viewer's window size.
pub const CAP_STREAM_RESIZE: u32 = 1 << 9;
/// HEVC region updates (`regions`), granted per session through the Hello's stream trailer.
pub const CAP_HEVC_REGIONS: u32 = 1 << 10;
// Local Windows/cross-crate extensions occupy the high half of `caps` (and the trailing `ext_flags`
// u32 on T_HELLO) so bits 0..=15 remain reserved for upstream v1.0.0+ capabilities.
pub const CODEC_H264: u8 = 0;
pub const CODEC_HEVC: u8 = 1;
pub const CODEC_RIV: u8 = 2;

pub const CAP_ALL_DISPLAYS: u32 = 1 << 16;
pub const CAP_POWER_CTL: u32 = 1 << 17;
pub const CAP_CLIP_RICH: u32 = 1 << 18;
pub const CAP_FILE_MGMT: u32 = 1 << 19;
pub const CAP_HOST_HUD: u32 = 1 << 20;
pub const CAP_FEC: u32 = 1 << 21;
pub const CAP_OPUS_AUDIO: u32 = 1 << 22;
pub const CAP_WAN_MODE: u32 = 1 << 23;
pub const CAP_RIV: u32 = 1 << 24;
/// P2P bridge sends each video frame on its own QUIC unidirectional stream (with RESET_STREAM on stale frames).
pub const CAP_P2P_FRAME_STREAMS: u32 = 1 << 25;
/// Reed-Solomon SIMD video FEC (`U_VIDEO_FEC_RS`), supersedes XOR FEC when negotiated on datagram paths.
pub const CAP_FEC_RS: u32 = 1 << 26;
/// Multi-monitor independent popout window support (`T_POPOUT_HELLO`).
pub const CAP_POPOUT: u32 = 1 << 27;
/// Single-app handoff support (`T_APP_LIST_REQ` / `T_APP_LIST` / `T_APP_HANDOFF` / `T_APP_STATE`).
pub const CAP_APP_HANDOFF: u32 = 1 << 28;
pub const EXT_CAPS_VIEWER: u32 = CAP_ALL_DISPLAYS
    | CAP_POWER_CTL
    | CAP_CLIP_RICH
    | CAP_FILE_MGMT
    | CAP_HOST_HUD
    | CAP_FEC
    | CAP_RIV
    | CAP_P2P_FRAME_STREAMS
    | CAP_FEC_RS
    | CAP_POPOUT
    | CAP_APP_HANDOFF;

/// What a host that sends no capability field can do.
pub fn legacy_caps(host_os: u8) -> u32 {
    let common = CAP_PRIVACY_COVER
        | CAP_PRIVACY_DISPLAYS_OFF
        | CAP_PRIVACY_IMAGE
        | CAP_SMALL_PACKETS
        | CAP_FILE_PULL
        | CAP_VIRTUAL_DISPLAY
        | CAP_STREAM_RESIZE;
    if host_os == OS_WINDOWS {
        common | CAP_SUPER_SCREEN | CAP_SECURE_DESKTOP | CAP_INPUT_BLOCKED
    } else {
        common
    }
}

#[derive(Default)]
pub struct Writer(pub Vec<u8>);

impl Writer {
    pub fn with_capacity(n: usize) -> Self {
        Writer(Vec::with_capacity(n))
    }
    pub fn u8(&mut self, v: u8) -> &mut Self {
        self.0.push(v);
        self
    }
    pub fn u16(&mut self, v: u16) -> &mut Self {
        self.0.extend_from_slice(&v.to_le_bytes());
        self
    }
    pub fn i16(&mut self, v: i16) -> &mut Self {
        self.0.extend_from_slice(&v.to_le_bytes());
        self
    }
    pub fn u32(&mut self, v: u32) -> &mut Self {
        self.0.extend_from_slice(&v.to_le_bytes());
        self
    }
    pub fn u64(&mut self, v: u64) -> &mut Self {
        self.0.extend_from_slice(&v.to_le_bytes());
        self
    }
    pub fn bytes(&mut self, b: &[u8]) -> &mut Self {
        self.0.extend_from_slice(b);
        self
    }
    /// u8 length + UTF-8 (truncated to 255 bytes on a char boundary).
    pub fn str8(&mut self, s: &str) -> &mut Self {
        let mut n = s.len().min(255);
        while !s.is_char_boundary(n) {
            n -= 1;
        }
        self.u8(n as u8).bytes(&s.as_bytes()[..n])
    }
    /// u16 length + UTF-8 (truncated to 65535 bytes on a char boundary).
    pub fn str16(&mut self, s: &str) -> &mut Self {
        let mut n = s.len().min(u16::MAX as usize);
        while !s.is_char_boundary(n) {
            n -= 1;
        }
        self.u16(n as u16).bytes(&s.as_bytes()[..n])
    }
    pub fn udp_header(&mut self, ty: u8, flags: u8, token: u32) -> &mut Self {
        self.u16(MAGIC).u8(ty).u8(flags).u32(token)
    }
}

pub struct Reader<'a> {
    b: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    pub fn new(b: &'a [u8]) -> Self {
        Reader { b, pos: 0 }
    }
    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        if self.pos + n > self.b.len() {
            return None;
        }
        let s = &self.b[self.pos..self.pos + n];
        self.pos += n;
        Some(s)
    }
    pub fn u8(&mut self) -> Option<u8> {
        self.take(1).map(|s| s[0])
    }
    pub fn u16(&mut self) -> Option<u16> {
        self.take(2).map(|s| u16::from_le_bytes([s[0], s[1]]))
    }
    pub fn u32(&mut self) -> Option<u32> {
        self.take(4).map(|s| u32::from_le_bytes(s.try_into().unwrap()))
    }
    pub fn u64(&mut self) -> Option<u64> {
        self.take(8).map(|s| u64::from_le_bytes(s.try_into().unwrap()))
    }
    pub fn bytes(&mut self, n: usize) -> Option<&'a [u8]> {
        self.take(n)
    }
    /// u8 length + UTF-8.
    pub fn str8(&mut self) -> Option<String> {
        let n = self.u8()? as usize;
        Some(String::from_utf8_lossy(self.take(n)?).into_owned())
    }
    /// u16 length + UTF-8.
    pub fn str16(&mut self) -> Option<String> {
        let n = self.u16()? as usize;
        Some(String::from_utf8_lossy(self.take(n)?).into_owned())
    }
    pub fn rest(&mut self) -> &'a [u8] {
        let s = &self.b[self.pos..];
        self.pos = self.b.len();
        s
    }
}

/// A display of the host, as advertised in discovery replies and HelloAck.
#[derive(Clone, Debug, PartialEq)]
pub struct DisplayInfo {
    pub id: u32,
    pub width: u16,
    pub height: u16,
    pub main: bool,
    pub name: String,
}

pub fn write_displays(w: &mut Writer, displays: &[DisplayInfo]) {
    w.u8(displays.len().min(255) as u8);
    for d in displays.iter().take(255) {
        w.u32(d.id).u16(d.width).u16(d.height).u8(d.main as u8).str8(&d.name);
    }
}

pub fn read_displays(r: &mut Reader) -> Option<Vec<DisplayInfo>> {
    let n = r.u8()?;
    let mut v = Vec::with_capacity(n as usize);
    for _ in 0..n {
        v.push(DisplayInfo { id: r.u32()?, width: r.u16()?, height: r.u16()?, main: r.u8()? != 0, name: r.str8()? });
    }
    Some(v)
}

/// `[format: u8][plain_len: u32][plain_utf8][rich_bytes]`.
/// Returns `None` if `format` is unsupported or total size exceeds `CLIP_RICH_MAX_BYTES`.
pub fn encode_rich_clipboard(format: u8, plain: &str, rich: &[u8]) -> Option<Vec<u8>> {
    if !matches!(format, CLIP_HTML | CLIP_RTF) || rich.is_empty() {
        return None;
    }
    let plain_bytes = plain.as_bytes();
    let total = 1usize.checked_add(4)?.checked_add(plain_bytes.len())?.checked_add(rich.len())?;
    if total > CLIP_RICH_MAX_BYTES {
        return None;
    }
    let mut w = Writer::with_capacity(total);
    w.u8(format).u32(plain_bytes.len() as u32).bytes(plain_bytes).bytes(rich);
    Some(w.0)
}

/// Decodes a rich clipboard payload after its leading `format` byte (`CLIP_HTML` / `CLIP_RTF`).
pub fn decode_rich_clipboard(body_after_format: &[u8]) -> Option<(String, Vec<u8>)> {
    let mut r = Reader::new(body_after_format);
    let plain_len = r.u32()? as usize;
    let plain = String::from_utf8_lossy(r.bytes(plain_len)?).into_owned();
    let rich = r.rest().to_vec();
    (!rich.is_empty()).then_some((plain, rich))
}

/// Truncates a UTF-8 string to at most `max_bytes` on a character boundary.
fn clamp_utf8(s: &str, max_bytes: usize) -> &str {
    let mut n = s.len().min(max_bytes);
    while !s.is_char_boundary(n) {
        n -= 1;
    }
    &s[..n]
}

/// One candidate window returned in `T_APP_LIST`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AppEntry {
    pub item_id: u64,
    pub hwnd: u64,
    pub pid: u32,
    pub elevation: u8,
    pub flags: u8,
    pub title: String,
    pub exe: String,
}

/// Reply payload for `T_APP_LIST`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AppListReply {
    pub request_id: u32,
    pub ok: bool,
    pub items: Vec<AppEntry>,
    pub message: String,
}

/// Request payload for `T_APP_HANDOFF`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AppHandoffReq {
    pub operation_id: u32,
    pub action: u8,
    pub item_id: u64,
    pub privacy_mode: u8,
    pub screen: Option<(u16, u16, u16)>,
}

/// State notification payload for `T_APP_STATE`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AppHandoffState {
    pub operation_id: u32,
    pub phase: u8,
    pub reason: u8,
    pub effective_privacy: u8,
    pub title: String,
    pub message: String,
}

pub fn encode_app_list(reply: &AppListReply) -> Vec<u8> {
    let msg = clamp_utf8(&reply.message, APP_TEXT_MAX_BYTES);
    let mut encoded_items: Vec<Vec<u8>> = Vec::new();
    let base_overhead = 4 + 1 + 2 + 2 + msg.len();
    let mut total = base_overhead;
    for item in reply.items.iter().take(APP_LIST_MAX_ITEMS) {
        let title = clamp_utf8(&item.title, APP_TEXT_MAX_BYTES);
        let exe = clamp_utf8(&item.exe, APP_TEXT_MAX_BYTES);
        let entry_len = 8 + 8 + 4 + 1 + 1 + 2 + title.len() + 2 + exe.len();
        if total + entry_len > APP_LIST_MAX_PAYLOAD {
            break;
        }
        let mut ew = Writer::with_capacity(entry_len);
        ew.u64(item.item_id)
            .u64(item.hwnd)
            .u32(item.pid)
            .u8(item.elevation)
            .u8(item.flags)
            .str16(title)
            .str16(exe);
        total += ew.0.len();
        encoded_items.push(ew.0);
    }
    let mut w = Writer::with_capacity(total);
    w.u32(reply.request_id)
        .u8(if reply.ok { 0 } else { 1 })
        .u16(encoded_items.len() as u16);
    for b in encoded_items {
        w.bytes(&b);
    }
    w.str16(msg);
    w.0
}

pub fn decode_app_list(body: &[u8]) -> Option<AppListReply> {
    let mut r = Reader::new(body);
    let request_id = r.u32()?;
    let ok = r.u8()? == 0;
    let count = r.u16()? as usize;
    if count > APP_LIST_MAX_ITEMS {
        return None;
    }
    let mut items = Vec::with_capacity(count);
    for _ in 0..count {
        items.push(AppEntry {
            item_id: r.u64()?,
            hwnd: r.u64()?,
            pid: r.u32()?,
            elevation: r.u8()?,
            flags: r.u8()?,
            title: r.str16()?,
            exe: r.str16()?,
        });
    }
    let message = r.str16()?;
    Some(AppListReply { request_id, ok, items, message })
}

pub fn encode_app_handoff(req: &AppHandoffReq) -> Vec<u8> {
    let mut w = Writer::with_capacity(24);
    w.u32(req.operation_id).u8(req.action);
    if req.action == APP_ACTION_ATTACH {
        let (sw, sh, sc) = req.screen.unwrap_or((0, 0, 0));
        w.u64(req.item_id).u8(req.privacy_mode).u16(sw).u16(sh).u16(sc);
    }
    w.0
}

pub fn decode_app_handoff(body: &[u8]) -> Option<AppHandoffReq> {
    let mut r = Reader::new(body);
    let operation_id = r.u32()?;
    let action = r.u8()?;
    match action {
        APP_ACTION_DETACH => Some(AppHandoffReq {
            operation_id,
            action,
            item_id: 0,
            privacy_mode: PRIVACY_MODE_OFF,
            screen: None,
        }),
        APP_ACTION_ATTACH => {
            let item_id = r.u64()?;
            let privacy_mode = r.u8()?;
            let sw = r.u16()?;
            let sh = r.u16()?;
            let sc = r.u16()?;
            let screen = (sw > 0 && sh > 0).then_some((sw, sh, sc));
            Some(AppHandoffReq { operation_id, action, item_id, privacy_mode, screen })
        }
        _ => None,
    }
}

pub fn encode_app_state(st: &AppHandoffState) -> Vec<u8> {
    let title = clamp_utf8(&st.title, APP_TEXT_MAX_BYTES);
    let msg = clamp_utf8(&st.message, APP_TEXT_MAX_BYTES);
    let mut w = Writer::with_capacity(11 + title.len() + msg.len());
    w.u32(st.operation_id)
        .u8(st.phase)
        .u8(st.reason)
        .u8(st.effective_privacy)
        .str16(title)
        .str16(msg);
    w.0
}

pub fn decode_app_state(body: &[u8]) -> Option<AppHandoffState> {
    let mut r = Reader::new(body);
    Some(AppHandoffState {
        operation_id: r.u32()?,
        phase: r.u8()?,
        reason: r.u8()?,
        effective_privacy: r.u8()?,
        title: r.str16()?,
        message: r.str16()?,
    })
}

#[cfg(test)]
mod app_handoff_tests {
    use super::*;

    #[test]
    fn app_list_round_trip_and_bounds() {
        let reply = AppListReply {
            request_id: 42,
            ok: true,
            items: vec![AppEntry {
                item_id: 7,
                hwnd: 0x1234,
                pid: 9001,
                elevation: APP_ELEV_ELEVATED,
                flags: APP_F_RESIZABLE,
                title: "MATLAB R2026a".into(),
                exe: "MATLAB.exe".into(),
            }],
            message: String::new(),
        };
        let raw = encode_app_list(&reply);
        assert!(raw.len() <= APP_LIST_MAX_PAYLOAD);
        assert_eq!(decode_app_list(&raw), Some(reply));

        // Oversized list is safely capped without exceeding APP_LIST_MAX_PAYLOAD.
        let huge = AppListReply {
            request_id: 9,
            ok: true,
            items: (0..300)
                .map(|i| AppEntry {
                    item_id: i,
                    hwnd: i,
                    pid: i as u32,
                    elevation: APP_ELEV_NORMAL,
                    flags: APP_F_RESIZABLE,
                    title: "A".repeat(2000),
                    exe: "B".repeat(2000),
                })
                .collect(),
            message: "ok".into(),
        };
        let raw_huge = encode_app_list(&huge);
        assert!(raw_huge.len() <= APP_LIST_MAX_PAYLOAD);
        let decoded = decode_app_list(&raw_huge).unwrap();
        assert!(decoded.items.len() <= APP_LIST_MAX_ITEMS);
        assert!(decoded.items[0].title.len() <= APP_TEXT_MAX_BYTES);
    }

    #[test]
    fn app_handoff_and_state_round_trip() {
        let attach = AppHandoffReq {
            operation_id: 11,
            action: APP_ACTION_ATTACH,
            item_id: 99,
            privacy_mode: PRIVACY_MODE_DISPLAYS_OFF,
            screen: Some((1920, 1080, 125)),
        };
        assert_eq!(decode_app_handoff(&encode_app_handoff(&attach)), Some(attach));

        let detach = AppHandoffReq {
            operation_id: 12,
            action: APP_ACTION_DETACH,
            item_id: 0,
            privacy_mode: PRIVACY_MODE_OFF,
            screen: None,
        };
        assert_eq!(decode_app_handoff(&encode_app_handoff(&detach)), Some(detach));

        let state = AppHandoffState {
            operation_id: 11,
            phase: APP_PHASE_ATTACHED,
            reason: APP_REASON_NONE,
            effective_privacy: PRIVACY_DISPLAYS_OFF,
            title: "Visual Studio Code".into(),
            message: String::new(),
        };
        assert_eq!(decode_app_state(&encode_app_state(&state)), Some(state));
    }
}
