use anyhow::{bail, Context, Result};
use hidapi::{HidApi, HidDevice, HidError};
use std::cell::RefCell;
use std::fmt;
use std::time::{Duration, Instant};

use tracing::{debug, info};

use blackshark_protocol::{Report, ResponseStatus, REPORT_LEN};

const VID: u16 = 0x1532;
const XBOX_PID: u16 = 0x0a55;

/// Product IDs for the dongle, covering both the PC and Xbox editions —
/// they share the same proprietary HID protocol.
const PIDS: &[u16] = &[
    0x0577, // BlackShark V3 Pro
    XBOX_PID,
];

pub struct Device {
    hid: HidDevice,
    link_events: RefCell<LinkEvents>,
}

impl Device {
    fn read_input(&self, buf: &mut [u8], timeout_ms: i32) -> Result<usize, DeviceError> {
        self.hid
            .read_timeout(buf, timeout_ms)
            .map_err(|source| DeviceError::Io {
                operation: "read",
                source,
            })
    }

    /// Poll the interrupt endpoint without waiting for new input.
    pub fn drain_inputs(&self) -> Result<(), DeviceError> {
        drain_inputs(
            &mut |buf, timeout_ms| self.read_input(buf, timeout_ms),
            &mut self.link_events.borrow_mut(),
        )
    }

    /// Take the observed link transitions in the order they arrived.
    pub fn take_link_events(&self) -> Vec<LinkEvent> {
        std::mem::take(&mut self.link_events.borrow_mut().pending)
    }
}

/// Open the BlackShark V3 Pro HID device.
///
/// Must open interface 5 specifically — the dongle exposes multiple HID interfaces
/// and api.open(VID, PID) picks the first enumerated, which varies across systems.
/// Interface 5 is the proprietary control interface (interrupt IN, endpoint 0x84).
pub fn open() -> Result<Device> {
    let api = HidApi::new().context("failed to initialise hidapi")?;

    let mut target = None;
    let mut seen = Vec::new();
    for info in api.device_list() {
        if info.vendor_id() == VID && PIDS.contains(&info.product_id()) {
            let path = info.path().to_string_lossy();
            debug!(
                interface = info.interface_number(),
                path = %path,
                "found BlackShark hidraw interface"
            );
            seen.push(format!("{}=if{}", path, info.interface_number()));
            if info.interface_number() == 5 {
                target = Some(info.clone());
            }
        }
    }

    match target {
        None if seen.is_empty() => bail!(
            "BlackShark V3 Pro (1532:0577 or 1532:0a55 Xbox) not visible to hidapi — is the dongle plugged in, \
             and does your user have access to /dev/hidraw* (udev rule installed, dongle replugged)?"
        ),
        None => bail!(
            "BlackShark V3 Pro found but has no HID interface 5 (saw: {}) — \
             firmware may use a different interface layout; please report this",
            seen.join(", ")
        ),
        Some(info) => {
            let path = info.path().to_string_lossy().into_owned();
            let dev = info.open_device(&api).with_context(|| {
                format!("found {path} but failed to open it — check udev permissions (ls -l {path})")
            })?;
            info!(
                path = %path,
                release = format_args!("{:#06x}", info.release_number()),
                product = info.product_string().unwrap_or("?"),
                "opened BlackShark control interface"
            );
            Ok(Device {
                hid: dev,
                link_events: RefCell::new(LinkEvents {
                    enabled: info.product_id() == XBOX_PID,
                    pending: Vec::new(),
                }),
            })
        }
    }
}

#[derive(Debug)]
pub enum DeviceError {
    Io {
        operation: &'static str,
        source: HidError,
    },
    ShortWrite {
        expected: usize,
        actual: usize,
    },
    LinkInterrupted,
    NoResponse,
    Busy,
    DeviceStatus(ResponseStatus),
    MalformedResponse,
}

impl fmt::Display for DeviceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io { operation, .. } => write!(f, "HID {operation} failed"),
            Self::ShortWrite { expected, actual } => {
                write!(
                    f,
                    "short HID write: expected {expected} bytes, wrote {actual}"
                )
            }
            Self::LinkInterrupted => write!(f, "headset wireless link went down before HID write"),
            Self::NoResponse => write!(f, "no response from dongle"),
            Self::Busy => write!(f, "device busy"),
            Self::DeviceStatus(status) => write!(f, "device returned error status: {status:?}"),
            Self::MalformedResponse => write!(f, "malformed HID response"),
        }
    }
}

impl std::error::Error for DeviceError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LinkEvent {
    Down,
    Up,
}

struct LinkEvents {
    enabled: bool,
    pending: Vec<LinkEvent>,
}

impl LinkEvents {
    fn observe(&mut self, frame: &[u8]) -> bool {
        if !self.enabled || frame.len() != REPORT_LEN {
            return false;
        }
        // The Xbox dongle sends this notice when the headset's RF link changes.
        if frame[..2] != [0x02, 0x02] || frame[6] != 0x06 || frame[9..13] != [0, 0x20, 2, 2] {
            return false;
        }
        let event = match frame[13] {
            0 => LinkEvent::Down,
            1 => LinkEvent::Up,
            _ => return false,
        };
        if self.pending.last() != Some(&event) {
            debug!(?event, "observed headset link notice");
            self.pending.push(event);
        }
        true
    }
}

const RESPONSE_TIMEOUT: Duration = Duration::from_secs(2);
const BUSY_ATTEMPTS: u32 = 3;
const BUSY_BACKOFF: Duration = Duration::from_millis(150);
const MAX_DRAIN_REPORTS: usize = 64;
// Read one extra byte so an oversized input cannot be truncated to a valid-looking report.
const INPUT_BUFFER_LEN: usize = REPORT_LEN + 1;

fn drain_inputs(
    read: &mut impl FnMut(&mut [u8], i32) -> Result<usize, DeviceError>,
    link_events: &mut LinkEvents,
) -> Result<(), DeviceError> {
    let mut buf = [0u8; INPUT_BUFFER_LEN];
    for _ in 0..MAX_DRAIN_REPORTS {
        let n = read(&mut buf, 0)?;
        if n == 0 {
            break;
        }
        if !link_events.observe(&buf[..n]) {
            debug!(rx = %hex(&buf[..n.min(16)]), "discarding queued report");
        }
    }
    Ok(())
}

fn read_response(
    read: &mut impl FnMut(&mut [u8], i32) -> Result<usize, DeviceError>,
    request: &Report,
    link_events: &mut LinkEvents,
    deadline: Instant,
) -> Result<Report, DeviceError> {
    let request = request.as_bytes();
    let mut malformed = false;
    let mut buf = [0u8; INPUT_BUFFER_LEN];
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        let n = read(&mut buf, remaining.as_millis().max(1) as i32)?;
        if n == 0 {
            break;
        }
        let frame = &buf[..n];
        if link_events.observe(frame) {
            continue;
        }
        // Valid replies echo the report ID, transaction and class. Some commands
        // return a different command ID, including battery reads and ANC writes.
        if n < 12
            || frame[0] != request[0]
            || frame[2] != request[2]
            || frame[10] != request[10]
            || frame[11] != 0x01
        {
            debug!(rx = %hex(&frame[..n.min(16)]), "ignoring unrelated report");
            continue;
        }
        // A successful response declares class, subtype and command plus at most 49 arguments.
        if n != REPORT_LEN || (frame[1] == 0x02 && !(3..=52).contains(&frame[6])) {
            malformed = true;
            debug!(len = n, data_size = frame[6], "ignoring malformed reply");
            continue;
        }
        return Ok(Report::from_bytes(
            frame.try_into().expect("validated report length"),
        ));
    }
    if malformed {
        Err(DeviceError::MalformedResponse)
    } else {
        Err(DeviceError::NoResponse)
    }
}

/// Space-separated hex of the report header (enough to see status, class, id, first args).
fn hex(bytes: &[u8]) -> String {
    bytes
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Send a report and wait for its response without losing queued link notices.
pub fn send(dev: &Device, report: &Report) -> Result<Report, DeviceError> {
    send_report(
        report,
        &mut dev.link_events.borrow_mut(),
        |buf, timeout_ms| dev.read_input(buf, timeout_ms),
        |data| {
            dev.hid.write(data).map_err(|source| DeviceError::Io {
                operation: "write",
                source,
            })
        },
    )
}

fn send_report(
    report: &Report,
    link_events: &mut LinkEvents,
    mut read: impl FnMut(&mut [u8], i32) -> Result<usize, DeviceError>,
    mut write: impl FnMut(&[u8]) -> Result<usize, DeviceError>,
) -> Result<Report, DeviceError> {
    let deadline = Instant::now() + RESPONSE_TIMEOUT;
    for attempt in 1..=BUSY_ATTEMPTS {
        drain_inputs(&mut read, link_events)?;
        // Let the caller handle a queued down transition before another write,
        // even if the headset also reconnected while reports were in flight.
        if link_events.pending.contains(&LinkEvent::Down) {
            return Err(DeviceError::LinkInterrupted);
        }
        if Instant::now() >= deadline {
            return Err(if attempt == 1 {
                DeviceError::NoResponse
            } else {
                DeviceError::Busy
            });
        }
        debug!(tx = %hex(&report.as_bytes()[..16]), "send");
        let actual = write(report.as_bytes())?;
        if actual != REPORT_LEN {
            return Err(DeviceError::ShortWrite {
                expected: REPORT_LEN,
                actual,
            });
        }
        let response = match read_response(&mut read, report, link_events, deadline) {
            Err(DeviceError::NoResponse) if attempt > 1 => return Err(DeviceError::Busy),
            result => result?,
        };
        debug!(rx = %hex(&response.as_bytes()[..16]), "recv");
        match response.status() {
            ResponseStatus::Ok => return Ok(response),
            ResponseStatus::Busy if attempt < BUSY_ATTEMPTS => {
                if link_events.pending.contains(&LinkEvent::Down) {
                    return Err(DeviceError::LinkInterrupted);
                }
                std::thread::sleep(
                    BUSY_BACKOFF.min(deadline.saturating_duration_since(Instant::now())),
                );
            }
            ResponseStatus::Busy => break,
            status => return Err(DeviceError::DeviceStatus(status)),
        }
    }
    Err(DeviceError::Busy)
}

#[cfg(test)]
mod tests {
    use super::*;

    const BATTERY_REPLY: [u8; 16] = [
        0x02, 0x02, 0x60, 0, 0, 0, 0x05, 0, 0, 0x80, 0x21, 0x01, 0x01, 0x54, 0, 0,
    ];
    const ANC_REPLY: [u8; 16] = [
        0x02, 0x02, 0x60, 0, 0, 0, 0x05, 0, 0, 0x80, 0x92, 0x01, 0x01, 0, 0, 0,
    ];

    fn xbox_events() -> LinkEvents {
        LinkEvents {
            enabled: true,
            pending: Vec::new(),
        }
    }

    fn captured_frame(header: [u8; 16]) -> Vec<u8> {
        // Debug logs record the header and first arguments, rather than the whole frame.
        let mut frame = vec![0; REPORT_LEN];
        frame[..header.len()].copy_from_slice(&header);
        frame
    }

    fn captured_link_notice(state: u8) -> Vec<u8> {
        captured_frame([
            0x02, 0x02, 0x60, 0, 0, 0, 0x06, 0, 0, 0, 0x20, 2, 2, state, 0, 0,
        ])
    }

    fn read_frames(
        frames: impl IntoIterator<Item = Vec<u8>>,
    ) -> impl FnMut(&mut [u8], i32) -> Result<usize, DeviceError> {
        let mut frames = frames.into_iter();
        move |buf, _| {
            let frame = frames.next().unwrap_or_default();
            buf[..frame.len()].copy_from_slice(&frame);
            Ok(frame.len())
        }
    }

    #[test]
    fn accepts_captured_reply_ids_without_requiring_command_id_echo() {
        for (request, header) in [
            (Report::new(0x60, 0x21, 0x00, &[0x00]), BATTERY_REPLY),
            (Report::new(0x60, 0x92, 0x02, &[1, 4, 0]), ANC_REPLY),
        ] {
            let mut read = read_frames([captured_frame(header)]);
            let reply = read_response(
                &mut read,
                &request,
                &mut xbox_events(),
                Instant::now() + RESPONSE_TIMEOUT,
            )
            .unwrap();
            assert_eq!(reply.as_bytes()[..16], header);
            assert_ne!(reply.as_bytes()[12], request.as_bytes()[12]);
        }
    }

    #[test]
    fn ignores_unrelated_headers_and_malformed_replies_until_a_valid_reply_arrives() {
        let correct = captured_frame(BATTERY_REPLY);
        let wrong_headers = [(0, 0x07), (2, 0x61), (10, 0x20), (11, 0x02)];
        let invalid = wrong_headers.into_iter().map(|(index, value)| {
            let mut frame = correct.clone();
            frame[index] = value;
            frame[13] = 3;
            frame
        });
        let mut malformed = correct.clone();
        malformed[6] = 53;
        let mut read = read_frames(invalid.chain([malformed, correct.clone()]));
        let request = Report::new(0x60, 0x21, 0, &[0]);
        let reply = read_response(
            &mut read,
            &request,
            &mut xbox_events(),
            Instant::now() + RESPONSE_TIMEOUT,
        )
        .unwrap();
        assert_eq!(reply.as_bytes().as_slice(), correct);
    }

    #[test]
    fn distinguishes_malformed_matching_reports_from_silence() {
        let request = Report::new(0x60, 0x21, 0, &[0]);
        let mut invalid_lengths = vec![
            captured_frame(BATTERY_REPLY),
            captured_frame(BATTERY_REPLY),
            captured_frame(BATTERY_REPLY),
            captured_frame(BATTERY_REPLY),
        ];
        invalid_lengths[0][6] = 2;
        invalid_lengths[1][6] = 53;
        invalid_lengths[2].pop();
        invalid_lengths[3].push(0);
        for invalid in invalid_lengths {
            let result = read_response(
                &mut read_frames([invalid]),
                &request,
                &mut xbox_events(),
                Instant::now() + RESPONSE_TIMEOUT,
            );
            assert!(matches!(result, Err(DeviceError::MalformedResponse)));
        }
        let result = read_response(
            &mut read_frames([]),
            &request,
            &mut xbox_events(),
            Instant::now() + RESPONSE_TIMEOUT,
        );
        assert!(matches!(result, Err(DeviceError::NoResponse)));
    }

    #[test]
    fn accepts_only_the_verified_xbox_link_notice() {
        let fixture = captured_link_notice(1);
        let mut events = xbox_events();
        for (index, value) in [
            (0, 7),
            (1, 3),
            (6, 5),
            (9, 0x80),
            (10, 0x21),
            (11, 1),
            (12, 1),
            (13, 2),
        ] {
            let mut invalid = fixture.clone();
            invalid[index] = value;
            assert!(!events.observe(&invalid));
        }
        assert!(!events.observe(&fixture[..REPORT_LEN - 1]));
        assert!(events.pending.is_empty());
        assert!(events.observe(&fixture));
        assert_eq!(events.pending, [LinkEvent::Up]);
        events.enabled = false;
        assert!(!events.observe(&captured_link_notice(0)));
        assert_eq!(events.pending, [LinkEvent::Up]);
    }

    #[test]
    fn preserves_queued_and_in_flight_notices_in_order_even_on_timeout() {
        let mut events = xbox_events();
        let request = Report::new(0x60, 0x21, 0, &[0]);
        let read = read_frames([
            captured_link_notice(1),
            Vec::new(),
            captured_link_notice(0),
            captured_link_notice(1),
            captured_link_notice(1),
        ]);
        let result = send_report(&request, &mut events, read, |data| Ok(data.len()));
        assert!(matches!(result, Err(DeviceError::NoResponse)));
        assert_eq!(
            events.pending,
            [LinkEvent::Up, LinkEvent::Down, LinkEvent::Up]
        );
    }

    #[test]
    fn queued_down_and_up_stop_the_initial_write_without_consuming_notices() {
        let mut events = xbox_events();
        let request = Report::new(0x60, 0x21, 0, &[0]);
        let result = send_report(
            &request,
            &mut events,
            read_frames([captured_link_notice(0), captured_link_notice(1)]),
            |_| panic!("a queued Down must stop the write"),
        );
        assert!(matches!(result, Err(DeviceError::LinkInterrupted)));
        assert_eq!(events.pending, [LinkEvent::Down, LinkEvent::Up]);
    }

    #[test]
    fn down_during_a_busy_attempt_stops_its_retry() {
        let mut busy = captured_frame(BATTERY_REPLY);
        busy[1] = 0x03;
        let mut events = xbox_events();
        let request = Report::new(0x60, 0x21, 0, &[0]);
        for frames in [
            [Vec::new(), captured_link_notice(0), busy.clone()],
            [Vec::new(), busy, captured_link_notice(0)],
        ] {
            let mut writes = 0;
            let result = send_report(&request, &mut events, read_frames(frames), |data| {
                writes += 1;
                Ok(data.len())
            });
            assert!(matches!(result, Err(DeviceError::LinkInterrupted)));
            assert_eq!(writes, 1);
            assert_eq!(std::mem::take(&mut events.pending), [LinkEvent::Down]);
        }
    }

    #[test]
    fn down_during_an_in_flight_request_preserves_its_matching_ack() {
        let mut events = xbox_events();
        let request = Report::new(0x60, 0x92, 0x02, &[1, 4, 0]);
        let response = send_report(
            &request,
            &mut events,
            read_frames([
                Vec::new(),
                captured_link_notice(0),
                captured_frame(ANC_REPLY),
            ]),
            |data| Ok(data.len()),
        )
        .unwrap();
        assert_eq!(response.as_bytes()[..16], ANC_REPLY);
        assert_eq!(events.pending, [LinkEvent::Down]);
    }

    #[test]
    fn bounds_the_nonblocking_drain() {
        let frame = captured_link_notice(0);
        let mut events = xbox_events();
        let mut reads = 0;
        drain_inputs(
            &mut |buf, timeout_ms| {
                assert_eq!(timeout_ms, 0);
                buf[..frame.len()].copy_from_slice(&frame);
                reads += 1;
                Ok(frame.len())
            },
            &mut events,
        )
        .unwrap();
        assert_eq!(reads, MAX_DRAIN_REPORTS);
        assert_eq!(events.pending, [LinkEvent::Down]);
    }

    #[test]
    fn rejects_a_short_write_before_waiting_for_a_reply() {
        let request = Report::new(0x60, 0x21, 0, &[0]);
        let result = send_report(
            &request,
            &mut xbox_events(),
            |_, timeout_ms| {
                assert_eq!(timeout_ms, 0);
                Ok(0)
            },
            |_| Ok(REPORT_LEN - 1),
        );
        assert!(matches!(
            result,
            Err(DeviceError::ShortWrite {
                expected: 64,
                actual: 63
            })
        ));
    }

    #[test]
    fn busy_retries_share_the_response_deadline() {
        let mut busy = captured_frame(BATTERY_REPLY);
        busy[1] = 0x03;
        busy[6] = 0;
        let mut read = read_frames([
            Vec::new(),
            busy.clone(),
            Vec::new(),
            busy.clone(),
            Vec::new(),
            busy,
        ]);
        let mut timeouts = Vec::new();
        let request = Report::new(0x60, 0x21, 0, &[0]);
        let result = send_report(
            &request,
            &mut xbox_events(),
            |buf, timeout_ms| {
                if timeout_ms != 0 {
                    timeouts.push(timeout_ms);
                }
                read(buf, timeout_ms)
            },
            |data| Ok(data.len()),
        );
        assert!(matches!(result, Err(DeviceError::Busy)));
        assert_eq!(timeouts.len(), BUSY_ATTEMPTS as usize);
        assert!(timeouts.windows(2).all(|pair| pair[0] > pair[1]));
    }
}
