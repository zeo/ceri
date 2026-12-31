// what the host makes of the packets on a line between two windows whose pages run in other
// processes. neither page is believed about where it is: the host knows which documents it gave
// each process, and puts that in

use super::window_pairs::{MAX_FRAMES, MAX_NESTING, MESSAGE, NAVIGATE, OpenerPolicy, STATE};
use super::*;
use crate::navigation::isolation::{Embedder, ResponsePolicy};

// the process at one end of a line, by what the host gave it
pub trait WindowSide {
    // the origin of the page its tab shows
    fn page_origin(&self) -> Option<String>;
    // whether a page, or a frame in it, is of an origin
    fn has_document_of(&self, origin: &str) -> bool;
    // what opener_policy made of the page
    fn opener_policy(&self) -> u8;
}

pub struct ArrivingPacket {
    pub packet: Vec<u8>,
    // where it sends the window, and the origin of the page that does
    pub leads_to: Option<(String, String)>,
}

// the cross-origin-opener-policy of a page as the packets tell it
pub fn opener_policy(url: &str, headers: &BTreeMap<String, String>) -> u8 {
    let trusted = AppUrl::parse_web(url).is_ok_and(|url| url.potentially_trustworthy());
    let header = headers.iter().find_map(|(name, value)| {
        let named = name.eq_ignore_ascii_case("cross-origin-opener-policy");
        (named && trusted).then_some(value.as_str())
    });
    let embedded = ResponsePolicy::from_headers(headers).embedder != Embedder::None;
    OpenerPolicy::parse(header, embedded) as u8
}

fn origin_of(address: &str) -> Option<String> {
    Some(AppUrl::parse_web(address).ok()?.origin().to_string())
}

// copies the windows of a STATE packet with other addresses
fn copy_windows(
    reader: &mut StorageReader,
    writer: &mut StorageWriter,
    depth: usize,
    address: &mut dyn FnMut(Option<String>, usize) -> Option<String>,
) -> io::Result<()> {
    if depth > MAX_NESTING {
        return Err(storage_invalid("frames are nested too deep"));
    }
    writer.write_u64(reader.read_u64()?);
    let name = reader.read_string(MAX_STORAGE_TEXT_BYTES, "window name")?;
    writer.write_string(&name, MAX_STORAGE_TEXT_BYTES, "window name")?;
    let page = reader.read_optional_string(MAX_STORAGE_TEXT_BYTES, "page address")?;
    let page = address(page, depth);
    writer.write_optional_string(page.as_deref(), MAX_STORAGE_TEXT_BYTES, "page address")?;
    let frames = reader.read_count(MAX_FRAMES, "frames")?;
    writer.write_count(frames, MAX_FRAMES, "frames")?;
    (0..frames).try_for_each(|_| copy_windows(reader, writer, depth + 1, address))
}

fn leaving(packet: &[u8], from: &dyn WindowSide) -> io::Result<Vec<u8>> {
    let mut reader = StorageReader::new(packet);
    let mut writer = StorageWriter::new();
    let kind = reader.read_u8()?;
    writer.write_u8(kind);
    match kind {
        STATE => {
            reader.read_u8()?;
            writer.write_u8(from.opener_policy());
            writer.write_u64(reader.read_u64()?);
            let own = from.page_origin();
            copy_windows(&mut reader, &mut writer, 0, &mut |page, depth| {
                let page = page?;
                let origin = origin_of(&page);
                match depth {
                    0 if origin == own => Some(page),
                    0 => own.as_ref().map(|own| format!("{own}/")),
                    _ => origin
                        .is_some_and(|it| from.has_document_of(&it))
                        .then_some(page),
                }
            })?;
        }
        MESSAGE => {
            writer.write_u64(reader.read_u64()?);
            writer.write_u64(reader.read_u64()?);
            let target = reader.read_optional_string(MAX_STORAGE_TEXT_BYTES, "origin")?;
            writer.write_optional_string(target.as_deref(), MAX_STORAGE_TEXT_BYTES, "origin")?;
            let origin = reader.read_string(MAX_STORAGE_TEXT_BYTES, "origin")?;
            let origin = match from.has_document_of(&origin) {
                true => origin.as_str(),
                false => "null",
            };
            writer.write_string(origin, MAX_STORAGE_TEXT_BYTES, "origin")?;
            writer.bytes.extend_from_slice(&packet[reader.offset..]);
        }
        NAVIGATE => {
            writer.write_u64(reader.read_u64()?);
            for label in ["page address", "referrer"] {
                let text = reader.read_string(MAX_STORAGE_TEXT_BYTES, label)?;
                writer.write_string(&text, MAX_STORAGE_TEXT_BYTES, label)?;
            }
            // who sends it there, which only the host at the other end reads
            let own = from.page_origin().unwrap_or_else(|| "null".into());
            writer.write_string(&own, MAX_STORAGE_TEXT_BYTES, "origin")?;
        }
        _ => {}
    }
    Ok(writer.bytes)
}

fn arriving(packet: &[u8], to: &dyn WindowSide) -> io::Result<Option<ArrivingPacket>> {
    let mut reader = StorageReader::new(packet);
    let mut writer = StorageWriter::new();
    let kind = reader.read_u8()?;
    let mut leads_to = None;
    match kind {
        STATE => {
            writer.write_u8(kind);
            writer.write_u8(reader.read_u8()?);
            writer.write_u64(reader.read_u64()?);
            let own = to.page_origin();
            copy_windows(&mut reader, &mut writer, 0, &mut |page, _| {
                let page = page?;
                let origin = origin_of(&page)?;
                // another origin learns no more than whose page it is
                match own.as_ref() == Some(&origin) {
                    true => Some(page),
                    false => Some(format!("{origin}/")),
                }
            })?;
        }
        MESSAGE => {
            reader.read_u64()?;
            reader.read_u64()?;
            let target = reader.read_optional_string(MAX_STORAGE_TEXT_BYTES, "origin")?;
            if target.is_some_and(|target| !to.has_document_of(&target)) {
                return Ok(None);
            }
            writer.bytes = packet.to_vec();
        }
        NAVIGATE => {
            reader.read_u64()?;
            let url = reader.read_string(MAX_STORAGE_TEXT_BYTES, "page address")?;
            reader.read_string(MAX_STORAGE_TEXT_BYTES, "referrer")?;
            writer.bytes = packet[..reader.offset].to_vec();
            leads_to = Some((url, reader.read_string(MAX_STORAGE_TEXT_BYTES, "origin")?));
        }
        _ => writer.bytes = packet.to_vec(),
    }
    Ok(Some(ArrivingPacket {
        packet: writer.bytes,
        leads_to,
    }))
}

// a packet as it may go on from the process that sent it, if it may
pub fn leaving_packet(packet: &[u8], from: &dyn WindowSide) -> Option<Vec<u8>> {
    leaving(packet, from).ok()
}

// the same as it may reach the process at the other end
pub fn arriving_packet(packet: &[u8], to: &dyn WindowSide) -> Option<ArrivingPacket> {
    arriving(packet, to).ok().flatten()
}

#[cfg(test)]
mod tests {
    use super::super::remote::WindowLink;
    use super::super::window_pairs::FarSide;
    use super::*;

    struct Tab(&'static [&'static str]);

    impl WindowSide for Tab {
        fn page_origin(&self) -> Option<String> {
            self.0.first().map(|origin| origin.to_string())
        }

        fn has_document_of(&self, origin: &str) -> bool {
            self.0.contains(&origin)
        }

        fn opener_policy(&self) -> u8 {
            2
        }
    }

    const EVIL: Tab = Tab(&["https://evil.test"]);
    const BANK: Tab = Tab(&["https://bank.test", "https://pay.test"]);

    fn origin_heard(packet: &[u8]) -> String {
        let mut reader = StorageReader::new(packet);
        reader.offset = 17;
        reader.read_optional_string(100, "").unwrap();
        reader.read_string(100, "").unwrap()
    }

    #[test]
    fn a_message_goes_under_the_origin_the_host_knows_and_only_to_its_target() {
        let message = |target, origin| {
            FarSide::message(0, 7, target, origin, &CloneValue::Bool(true)).unwrap()
        };
        let forged = leaving_packet(&message(None, "https://bank.test"), &EVIL).unwrap();
        assert_eq!(origin_heard(&forged), "null");
        let honest = message(Some("https://pay.test"), "https://evil.test");
        let sent = leaving_packet(&honest, &EVIL).unwrap();
        assert_eq!(sent, honest);
        assert_eq!(arriving_packet(&sent, &BANK).unwrap().packet, honest);
        assert!(arriving_packet(&sent, &EVIL).is_none());
        assert!(leaving_packet(&honest[..20], &EVIL).is_none());
    }

    #[test]
    fn a_window_learns_the_address_and_policy_the_host_knows() {
        let link = Rc::new(WindowLink::default());
        link.show(&AppUrl::parse_web("https://bank.test/in?code=1").unwrap());
        let far = FarSide::new("", None);
        far.window
            .show(&AppUrl::parse_web("https://bank.test/").unwrap());
        let state = far.state(&link, OpenerPolicy::Open).unwrap();
        let hear = |packet: &[u8]| {
            let side = FarSide::new("", None);
            side.receive(packet, &link).unwrap();
            (
                side.window.page().map(|page| page.to_string()),
                side.policy.get(),
            )
        };
        let same = OpenerPolicy::SameOrigin;
        let address = |address: &str| (Some(address.to_string()), same);
        // sent by the bank's process, and kept from the one that only says it is the bank
        let sent = leaving_packet(&state, &BANK).unwrap();
        assert_eq!(hear(&sent), address("https://bank.test/in?code=1"));
        let there = arriving_packet(&sent, &EVIL).unwrap().packet;
        assert_eq!(hear(&there), address("https://bank.test/"));
        let there = arriving_packet(&sent, &BANK).unwrap().packet;
        assert_eq!(hear(&there), address("https://bank.test/in?code=1"));
        // sent by another process under the bank's name
        let forged = leaving_packet(&state, &EVIL).unwrap();
        assert_eq!(hear(&forged), address("https://evil.test/"));
    }

    #[test]
    fn a_window_sent_elsewhere_tells_the_host_by_whom() {
        let far = FarSide::new("", None);
        far.navigate("https://bank.test/pay", "");
        let packet = far.outgoing().remove(0);
        let sent = leaving_packet(&packet, &EVIL).unwrap();
        let there = arriving_packet(&sent, &BANK).unwrap();
        assert_eq!(there.packet, packet);
        let by = ("https://bank.test/pay".into(), "https://evil.test".into());
        assert_eq!(there.leads_to, Some(by));
        assert!(arriving_packet(&packet, &BANK).is_none());
    }

    #[test]
    fn the_policy_of_a_page_counts_where_it_came_safely() {
        let policy = |url: &str, headers: &[(&str, &str)]| {
            let headers = headers
                .iter()
                .map(|(name, value)| (name.to_string(), value.to_string()));
            opener_policy(url, &headers.collect())
        };
        let coop = ("cross-origin-opener-policy", "same-origin");
        assert_eq!(policy("https://a.test/", &[]), 0);
        assert_eq!(policy("https://a.test/", &[coop]), 2);
        assert_eq!(policy("http://a.test/", &[coop]), 0);
        let coep = ("cross-origin-embedder-policy", "require-corp");
        assert_eq!(policy("https://a.test/", &[coop, coep]), 3);
    }
}
