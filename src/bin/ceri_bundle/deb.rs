// a debian package: the app folder under /usr/lib/<package>, its executable linked from
// /usr/bin, a desktop entry named for the identifier so the window's app id matches it, and the
// png and svg icons in the hicolor theme. dpkg's own triggers refresh the desktop and icon caches,
// so the package carries no maintainer scripts

use super::{Project, app_files};
use ceri_engine::gzip;
use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

const MAX_USTAR_MTIME: u64 = 0o77_777_777_777;
const MAX_AR_SIZE: usize = 9_999_999_999;
const MAX_ICON_DIM: u32 = 4096;
const MAX_ICON_BYTES: u64 = 8 * 1024 * 1024;

// winit loads these for x11 and wayland windows, whichever the session has
const DEPENDS: &str = "libgcc-s1, libxkbcommon0, libxkbcommon-x11-0, libx11-6, libx11-xcb1, \
    libxcursor1, libxi6, libxrandr2, libwayland-client0, libwayland-cursor0";
// media playback and sound load these when a page first plays something, and links open
// through xdg-open
const RECOMMENDS: &str = "libgstreamer1.0-0, libgstreamer-plugins-base1.0-0, \
    gstreamer1.0-plugins-good, gstreamer1.0-libav, libglib2.0-0t64 | libglib2.0-0, libpulse0, \
    xdg-utils";

enum Node {
    Directory,
    File { bytes: Vec<u8>, executable: bool },
    Link(String),
}

pub(super) fn write(
    project: &Project,
    app: &Path,
    output: &Path,
    sign_seed: Option<&[u8; 32]>,
) -> Result<PathBuf, Box<dyn Error>> {
    let mtime = resolve_mtime(std::env::var("SOURCE_DATE_EPOCH").ok().as_deref())?;
    write_with_mtime_and_seed(project, app, output, mtime, sign_seed)
}

#[cfg(test)]
fn write_with_mtime(
    project: &Project,
    app: &Path,
    output: &Path,
    mtime: u64,
) -> Result<PathBuf, Box<dyn Error>> {
    write_with_mtime_and_seed(project, app, output, mtime, None)
}

#[cfg_attr(debug_assertions, inline(never))]
fn write_with_mtime_and_seed(
    project: &Project,
    app: &Path,
    output: &Path,
    mtime: u64,
    sign_seed: Option<&[u8; 32]>,
) -> Result<PathBuf, Box<dyn Error>> {
    let mtime = mtime.min(MAX_USTAR_MTIME);
    let package = package_name(&project.binary)?;
    let version = debian_version(&project.version);
    check_debian_version(&version)?;
    let architecture = match std::env::consts::ARCH {
        "x86_64" => "amd64",
        "aarch64" => "arm64",
        "x86" => "i386",
        "arm" => "armhf",
        other => other,
    };

    let mut data = BTreeMap::new();
    let lib = format!("usr/lib/{package}");
    let mut glibc = None;
    let mut found_main_binary = false;
    for (relative, path) in app_files(app)? {
        let bytes = std::fs::read(&path)?;
        // windows mounts and some checkouts mark every file executable, so only programs keep it
        // while the main app binary is always shipped 0o755 regardless of staging umask
        let is_main = relative == project.binary;
        let program = bytes.starts_with(b"\x7fELF") || bytes.starts_with(b"#!");
        let executable =
            is_main || (program && std::fs::metadata(&path)?.permissions().mode() & 0o111 != 0);
        if is_main {
            if bytes.is_empty() {
                return Err(
                    format!("debian bundle main binary {} is empty", project.binary).into(),
                );
            }
            found_main_binary = true;
            glibc = needed_glibc(&bytes);
        }
        add(
            &mut data,
            &format!("{lib}/{relative}"),
            Node::File { bytes, executable },
        );
    }
    if !found_main_binary {
        return Err(format!("debian bundle is missing main binary {}", project.binary).into());
    }
    add(
        &mut data,
        &format!("usr/bin/{}", project.binary),
        Node::Link(format!("../lib/{package}/{}", project.binary)),
    );
    add(
        &mut data,
        &format!("usr/share/applications/{}.desktop", project.identifier),
        Node::File {
            bytes: desktop_entry(project).into_bytes(),
            executable: false,
        },
    );
    let mut seen_icons = BTreeSet::new();
    for icon in &project.icons {
        let bytes = super::read_regular_file_bounded(icon, MAX_ICON_BYTES, "debian icon")?;
        let ext = icon
            .extension()
            .and_then(|extension| extension.to_str())
            .map(str::to_ascii_lowercase);
        let (size, normalized_ext) = match ext.as_deref() {
            Some("png") => {
                let (width, height) = png_size(&bytes).ok_or_else(|| {
                    format!(
                        "{} is not a valid png icon (1..={MAX_ICON_DIM})",
                        icon.display()
                    )
                })?;
                (format!("{width}x{height}"), "png")
            }
            Some("svg") => {
                if !is_valid_svg(&bytes) {
                    return Err(format!("{} is not a valid svg icon", icon.display()).into());
                }
                ("scalable".to_owned(), "svg")
            }
            _ => continue,
        };
        let slot = format!("{size}/{normalized_ext}");
        if !seen_icons.insert(slot) {
            return Err(format!(
                "duplicate icon size {size} ({normalized_ext}) at {}",
                icon.display()
            )
            .into());
        }
        add(
            &mut data,
            &format!(
                "usr/share/icons/hicolor/{size}/apps/{}.{normalized_ext}",
                project.identifier
            ),
            Node::File {
                bytes,
                executable: false,
            },
        );
    }

    let installed: usize = data
        .values()
        .map(|node| match node {
            Node::File { bytes, .. } => bytes.len().div_ceil(1024),
            _ => 1,
        })
        .sum();
    let depends = match glibc {
        Some((major, minor)) => format!("libc6 (>= {major}.{minor}), {DEPENDS}"),
        None => format!("libc6, {DEPENDS}"),
    };
    let maintainer_raw = project
        .authors
        .first()
        .or(project.publisher.as_ref())
        .unwrap_or(&project.name);
    let maintainer = sanitize_control_field(maintainer_raw);
    let maintainer = if maintainer.is_empty() {
        sanitize_control_field(&project.name)
    } else {
        maintainer
    };
    let description_raw = project.description.as_deref().unwrap_or(&project.name);
    let description = sanitize_control_field(description_raw);
    let description = if description.is_empty() {
        sanitize_control_field(&project.name)
    } else {
        description
    };
    let control = format!(
        "Package: {package}\nVersion: {version}\nArchitecture: {architecture}\n\
         Maintainer: {maintainer}\nInstalled-Size: {installed}\nDepends: {depends}\n\
         Recommends: {RECOMMENDS}\nSection: misc\nPriority: optional\n\
         Description: {description}\n"
    );
    let mut control_tree = BTreeMap::new();
    add(
        &mut control_tree,
        "control",
        Node::File {
            bytes: control.into_bytes(),
            executable: false,
        },
    );

    let members = [
        ("debian-binary", b"2.0\n".to_vec()),
        ("control.tar.gz", gzip(&tar(&control_tree, mtime)?)),
        ("data.tar.gz", gzip(&tar(&data, mtime)?)),
    ];
    let deb_name = format!("{package}_{version}_{architecture}.deb");
    let mut archive = ar(&members, mtime)?;
    if let Some(seed) = sign_seed {
        let (_, sig_bytes) = super::sign::sign_artifact_bytes_with_meta(
            &deb_name,
            &archive,
            &project.identifier,
            &project.version,
            "linux",
            std::env::consts::ARCH,
            Some(mtime),
            seed,
        )?;
        push_ar_member(
            &mut archive,
            super::sign::DEB_EMBEDDED_SIG_MEMBER,
            &sig_bytes,
            mtime,
        )?;
    }
    let deb = output.join(deb_name);
    std::fs::write(&deb, archive)?;
    Ok(deb)
}

fn resolve_mtime(raw_epoch: Option<&str>) -> Result<u64, String> {
    if let Some(value) = raw_epoch {
        let parsed = value
            .trim()
            .parse::<u64>()
            .map_err(|_| format!("invalid SOURCE_DATE_EPOCH value {value:?}"))?;
        if parsed > MAX_USTAR_MTIME {
            return Err(format!(
                "SOURCE_DATE_EPOCH {parsed} exceeds ustar 11-digit octal limit"
            ));
        }
        return Ok(parsed);
    }
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs());
    Ok(now.min(MAX_USTAR_MTIME))
}

fn sanitize_control_field(value: &str) -> String {
    value
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn check_debian_version(version: &str) -> Result<(), String> {
    let valid = !version.is_empty()
        && version
            .bytes()
            .next()
            .is_some_and(|first| first.is_ascii_digit())
        && version
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'+' | b'-' | b'~' | b':'));
    match valid {
        true => Ok(()),
        false => Err(format!("invalid debian version {version:?}")),
    }
}

fn is_valid_svg(bytes: &[u8]) -> bool {
    let Ok(text) = std::str::from_utf8(bytes) else {
        return false;
    };
    let lower = text.to_ascii_lowercase();
    lower.contains("<svg")
}

// a node and every directory above it, keyed so that a directory sorts before what it holds
fn add(tree: &mut BTreeMap<String, Node>, path: &str, node: Node) {
    tree.insert("./".to_owned(), Node::Directory);
    let mut at = 0;
    while let Some(slash) = path[at..].find('/') {
        at += slash + 1;
        tree.insert(format!("./{}", &path[..at]), Node::Directory);
    }
    tree.insert(format!("./{path}"), node);
}

// debian package names are lowercase letters, digits and + - . and start with a letter or digit
fn package_name(binary: &str) -> Result<String, String> {
    let name = binary.to_ascii_lowercase().replace('_', "-");
    let valid = name.len() >= 2
        && name.starts_with(|first: char| first.is_ascii_alphanumeric())
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'));
    valid
        .then_some(name)
        .ok_or_else(|| format!("{binary} cannot name a debian package"))
}

// a semver pre-release sorts before its release, which in a debian version takes a tilde
fn debian_version(version: &str) -> String {
    let (release, build) = version.split_once('+').unwrap_or((version, ""));
    let mut debian = release.replacen('-', "~", 1);
    if !build.is_empty() {
        debian = format!("{debian}+{build}");
    }
    debian
}

// the newest glibc symbol version the executable asks for, read from its version names
fn needed_glibc(executable: &[u8]) -> Option<(u32, u32)> {
    let mut newest = None;
    for at in positions(executable, b"GLIBC_2.") {
        let digits = &executable[at + b"GLIBC_".len()..];
        let text: String = digits
            .iter()
            .take_while(|byte| byte.is_ascii_digit() || **byte == b'.')
            .map(|byte| *byte as char)
            .collect();
        let mut parts = text.split('.').map(|part| part.parse::<u32>());
        if let (Some(Ok(major)), Some(Ok(minor))) = (parts.next(), parts.next()) {
            newest = newest.max(Some((major, minor)));
        }
    }
    newest
}

fn positions<'a>(haystack: &'a [u8], needle: &'a [u8]) -> impl Iterator<Item = usize> + 'a {
    haystack
        .windows(needle.len())
        .enumerate()
        .filter(move |(_, window)| *window == needle)
        .map(|(at, _)| at)
}

fn png_size(png: &[u8]) -> Option<(u32, u32)> {
    if png.get(..8)? != b"\x89PNG\r\n\x1a\n" || png.get(12..16)? != b"IHDR" {
        return None;
    }
    let word = |at: usize| u32::from_be_bytes(png[at..at + 4].try_into().unwrap());
    let (w, h) = png.get(16..24).map(|_| (word(16), word(20)))?;
    ((1..=MAX_ICON_DIM).contains(&w) && (1..=MAX_ICON_DIM).contains(&h)).then_some((w, h))
}

fn quote_exec_arg(value: &str) -> String {
    let needs_quote = value
        .chars()
        .any(|c| c.is_whitespace() || "\"'`$\\><~|&;()*?#".contains(c));
    if !needs_quote {
        return value.to_string();
    }
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for ch in value.chars() {
        if matches!(ch, '"' | '`' | '$' | '\\') {
            out.push('\\');
        }
        out.push(ch);
    }
    out.push('"');
    out
}

fn desktop_entry(project: &Project) -> String {
    let mut entry = format!(
        "[Desktop Entry]\nVersion=1.0\nType=Application\nName={}\n",
        escape(&project.name)
    );
    if let Some(description) = &project.description {
        let line = sanitize_control_field(description);
        if !line.is_empty() {
            entry.push_str(&format!("Comment={}\n", escape(&line)));
        }
    }
    let exec = quote_exec_arg(&project.binary);
    if project.mime_types.is_empty() {
        entry.push_str(&format!("Exec={exec}\n"));
    } else {
        entry.push_str(&format!("Exec={exec} %U\n"));
    }
    entry.push_str(&format!(
        "Icon={}\nTerminal=false\nStartupNotify=true\nStartupWMClass={}\n",
        project.identifier, project.identifier
    ));
    let categories = if project.categories.is_empty() {
        "Utility;".to_string()
    } else {
        format!("{};", project.categories.join(";"))
    };
    entry.push_str(&format!("Categories={categories}\n"));
    if !project.mime_types.is_empty() {
        entry.push_str(&format!("MimeType={};\n", project.mime_types.join(";")));
    }
    entry
}

// the desktop entry specification escapes backslashes and line breaks in string values
fn escape(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace('\r', "\\r")
        .replace('\n', "\\n")
        .replace('\t', "\\t")
}

fn tar(tree: &BTreeMap<String, Node>, mtime: u64) -> Result<Vec<u8>, String> {
    let mut archive = Vec::new();
    for (path, node) in tree {
        let (kind, mode, size, link, bytes) = match node {
            Node::Directory => (b'5', 0o755, 0, "", &[][..]),
            Node::File { bytes, executable } => (
                b'0',
                if *executable { 0o755 } else { 0o644 },
                bytes.len(),
                "",
                &bytes[..],
            ),
            Node::Link(target) => (b'2', 0o777, 0, target.as_str(), &[][..]),
        };
        let mut header = [0_u8; 512];
        let (prefix, name) = split_name(path).ok_or_else(|| format!("{path} is too long"))?;
        if link.len() > 100 || size as u64 >= 1 << 33 {
            return Err(format!("{path} does not fit a tar header"));
        }
        header[..name.len()].copy_from_slice(name.as_bytes());
        octal(&mut header[100..108], mode);
        octal(&mut header[108..116], 0);
        octal(&mut header[116..124], 0);
        octal(&mut header[124..136], size as u64);
        octal(&mut header[136..148], mtime);
        header[156] = kind;
        header[157..157 + link.len()].copy_from_slice(link.as_bytes());
        header[257..265].copy_from_slice(b"ustar\x0000");
        header[265..269].copy_from_slice(b"root");
        header[297..301].copy_from_slice(b"root");
        header[345..345 + prefix.len()].copy_from_slice(prefix.as_bytes());
        header[148..156].fill(b' ');
        let sum: u32 = header.iter().map(|&byte| u32::from(byte)).sum();
        header[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
        archive.extend_from_slice(&header);
        archive.extend_from_slice(bytes);
        archive.resize(archive.len().next_multiple_of(512), 0);
    }
    archive.resize(archive.len() + 1024, 0);
    Ok(archive)
}

// ustar keeps up to 100 bytes of a path in its name field and the leading directories, up to
// 155 bytes, in its prefix
fn split_name(path: &str) -> Option<(&str, &str)> {
    if path.len() <= 100 {
        return Some(("", path));
    }
    let trimmed = path.trim_end_matches('/');
    path.char_indices()
        .filter(|&(at, c)| c == '/' && at < trimmed.len())
        .map(|(at, _)| (&path[..at], &path[at + 1..]))
        .find(|(prefix, name)| prefix.len() <= 155 && name.len() <= 100)
}

fn octal(field: &mut [u8], value: u64) {
    let text = format!("{value:0width$o}", width = field.len() - 1);
    field[..text.len()].copy_from_slice(text.as_bytes());
}

fn push_ar_member(
    archive: &mut Vec<u8>,
    name: &str,
    data: &[u8],
    mtime: u64,
) -> Result<(), String> {
    if mtime > 999_999_999_999 {
        return Err(format!("ar mtime {mtime} exceeds 12 decimal digits"));
    }
    if name.is_empty() || name.len() > 16 || name.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return Err(format!("invalid ar member name {name:?}"));
    }
    if data.len() > MAX_AR_SIZE {
        return Err(format!(
            "ar member {name} size {} exceeds limit {MAX_AR_SIZE}",
            data.len()
        ));
    }
    archive.extend(
        format!(
            "{name:<16}{mtime:<12}0     0     100644  {:<10}`\n",
            data.len()
        )
        .bytes(),
    );
    archive.extend_from_slice(data);
    if data.len() % 2 == 1 {
        archive.push(b'\n');
    }
    Ok(())
}

fn ar(members: &[(&str, Vec<u8>)], mtime: u64) -> Result<Vec<u8>, String> {
    let mut archive = b"!<arch>\n".to_vec();
    for (name, data) in members {
        push_ar_member(&mut archive, name, data, mtime)?;
    }
    Ok(archive)
}

// verifies the embedded _ceri.sig ar member appended after data.tar.gz per deb(5)
#[cfg_attr(not(test), allow(dead_code))]
#[cfg_attr(debug_assertions, inline(never))]
pub(super) fn verify_embedded_signature(
    deb_bytes: &[u8],
    expected_public_key: &[u8; 32],
) -> Result<super::sign::VerifiedDetachedSignature, String> {
    if !deb_bytes.starts_with(b"!<arch>\n") {
        return Err("deb archive missing ar magic header".to_string());
    }
    let mut cursor = 8usize;
    let mut member_names = Vec::new();
    let mut sig_slice: Option<(usize, &[u8])> = None;
    while cursor < deb_bytes.len() {
        let hdr = deb_bytes
            .get(cursor..cursor + 60)
            .ok_or_else(|| "truncated ar member header in deb".to_string())?;
        if &hdr[58..60] != b"`\n" {
            return Err("corrupt ar member header trailer in deb".to_string());
        }
        let name = std::str::from_utf8(&hdr[0..16])
            .map_err(|_| "non-utf8 ar member name in deb".to_string())?
            .trim_end();
        let size: usize = std::str::from_utf8(&hdr[48..58])
            .map_err(|_| "non-utf8 ar member size in deb".to_string())?
            .trim()
            .parse()
            .map_err(|_| "invalid ar member size in deb".to_string())?;
        let data_start = cursor + 60;
        let data_end = data_start
            .checked_add(size)
            .filter(|&end| end <= deb_bytes.len())
            .ok_or_else(|| format!("truncated ar member {name:?} in deb"))?;
        let next = data_end + (size % 2);
        if next > deb_bytes.len() {
            return Err(format!("truncated ar padding for member {name:?}"));
        }
        if name == super::sign::DEB_EMBEDDED_SIG_MEMBER {
            if sig_slice.is_some() {
                return Err("duplicate embedded signature member in deb".to_string());
            }
            if next != deb_bytes.len() {
                return Err("unexpected trailing data after embedded deb signature".to_string());
            }
            sig_slice = Some((cursor, &deb_bytes[data_start..data_end]));
        } else {
            if sig_slice.is_some() {
                return Err("unexpected ar member after embedded deb signature".to_string());
            }
            member_names.push(name);
        }
        cursor = next;
    }
    if member_names.as_slice() != ["debian-binary", "control.tar.gz", "data.tar.gz"] {
        return Err(format!(
            "unexpected deb member order {member_names:?} before embedded signature"
        ));
    }
    let (sig_offset, sig_bytes) =
        sig_slice.ok_or_else(|| "deb archive is missing embedded _ceri.sig member".to_string())?;
    super::sign::verify_artifact_signature_bytes(
        None,
        &deb_bytes[..sig_offset],
        sig_bytes,
        expected_public_key,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_and_names_follow_debian_policy() {
        assert_eq!(debian_version("1.2.3"), "1.2.3");
        assert_eq!(debian_version("1.2.3-beta.1"), "1.2.3~beta.1");
        assert_eq!(debian_version("1.2.3-rc-1+git.5"), "1.2.3~rc-1+git.5");
        assert_eq!(package_name("Clip_Recorder").unwrap(), "clip-recorder");
        assert!(package_name("x").is_err());
        assert!(package_name("_x").is_err());
    }

    #[test]
    fn the_newest_glibc_version_wins() {
        let names = b"\0GLIBC_2.2.5\0GLIBC_2.34\0GLIBC_PRIVATE\0GLIBC_2.17\0";
        assert_eq!(needed_glibc(names), Some((2, 34)));
        assert_eq!(needed_glibc(b"none"), None);
    }

    #[test]
    fn a_tree_lists_each_directory_before_what_it_holds() {
        let mut tree = BTreeMap::new();
        add(&mut tree, "usr/lib/app/assets/a.css", Node::Directory);
        add(&mut tree, "usr/lib/app-data", Node::Directory);
        add(
            &mut tree,
            "usr/bin/app",
            Node::Link("../lib/app/app".into()),
        );
        let paths: Vec<_> = tree.keys().map(String::as_str).collect();
        assert_eq!(paths[0], "./");
        for (index, path) in paths.iter().enumerate().skip(1) {
            let parent = &path[..path.trim_end_matches('/').rfind('/').unwrap() + 1];
            assert!(paths[..index].contains(&parent), "{path}");
        }
    }

    #[test]
    fn tar_headers_carry_long_paths_and_valid_checksums() {
        let long = format!("./usr/lib/app/{}/file.txt", "d".repeat(120));
        let mut tree = BTreeMap::new();
        tree.insert(
            long.clone(),
            Node::File {
                bytes: b"hello".to_vec(),
                executable: false,
            },
        );
        let archive = tar(&tree, 0).unwrap();
        assert_eq!(archive.len(), 512 * 2 + 1024);
        let header = &archive[..512];
        let field = |range: std::ops::Range<usize>| {
            String::from_utf8_lossy(&header[range])
                .trim_end_matches('\0')
                .to_owned()
        };
        assert_eq!(format!("{}/{}", field(345..500), field(0..100)), long);
        assert_eq!(field(124..136), "00000000005");
        let mut blank = header.to_vec();
        blank[148..156].fill(b' ');
        let sum: u32 = blank.iter().map(|&byte| u32::from(byte)).sum();
        assert_eq!(
            u32::from_str_radix(field(148..154).as_str(), 8).unwrap(),
            sum
        );
        assert_eq!(&archive[512..517], b"hello");
    }

    #[test]
    fn ar_members_are_padded_to_even_offsets() {
        let archive = ar(&[("debian-binary", b"2.0\n".to_vec()), ("x", vec![1])], 7).unwrap();
        assert!(archive.starts_with(
            b"!<arch>\ndebian-binary   7           0     0     100644  4         `\n2.0\n"
        ));
        assert_eq!(archive.len(), 8 + 60 + 4 + 60 + 2);
        assert!(ar(&[("name-exceeding-16b", vec![1])], 0).is_err());
    }

    #[test]
    fn deb_package_is_reproducible_with_strict_permissions_desktop_mime_and_control_sanitization() {
        use std::io::Write;
        use std::process::{Command, Stdio};

        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root =
            std::env::temp_dir().join(format!("ceri-deb-repro-{}-{nonce}", std::process::id()));
        let app = root.join("app");
        let out1 = root.join("out1");
        let out2 = root.join("out2");
        std::fs::create_dir_all(app.join("assets")).unwrap();
        std::fs::create_dir_all(&out1).unwrap();
        std::fs::create_dir_all(&out2).unwrap();

        // binary staged with 0o644 must still land 0o755 in data.tar.gz
        let bin_path = app.join("demo_app");
        std::fs::write(&bin_path, b"\x7fELF\0GLIBC_2.31\0payload").unwrap();
        std::fs::set_permissions(&bin_path, std::fs::Permissions::from_mode(0o644)).unwrap();

        // non-executable resource staged with 0o755 must be stripped to 0o644
        let asset_path = app.join("assets/note.txt");
        std::fs::write(&asset_path, b"hello").unwrap();
        std::fs::set_permissions(&asset_path, std::fs::Permissions::from_mode(0o755)).unwrap();

        let png_icon = root.join("icon16.png");
        let rgba = [10u8, 20, 30, 255].repeat(16 * 16);
        std::fs::write(&png_icon, ceri_engine::png_from_rgba(16, 16, &rgba)).unwrap();

        let svg_icon = root.join("icon.svg");
        std::fs::write(
            &svg_icon,
            b"<svg xmlns='http://www.w3.org/2000/svg' width='16' height='16'></svg>",
        )
        .unwrap();

        let project = Project {
            manifest: root.join("Cargo.toml"),
            target_directory: root.join("target"),
            identifier: "dev.ceri.demo".into(),
            name: "Demo App".into(),
            version: "1.2.3-beta.1".into(),
            description: Some("First line\nInjected: bad\r\nSecond line".into()),
            authors: vec!["Alice\nPriority: required <a@example.test>".into()],
            publisher: None,
            binary: "demo_app".into(),
            icons: vec![png_icon.clone(), svg_icon.clone()],
            resources: Vec::new(),
            sign_command: Vec::new(),
            mime_types: vec!["text/plain".into(), "application/vnd.ceri+json".into()],
            url_schemes: Vec::new(),
            categories: vec!["Utility".into(), "Development".into()],
            cargo_features: Vec::new(),
        };

        let mtime = 1_700_000_000u64;
        let deb1 = write_with_mtime(&project, &app, &out1, mtime).expect("first deb build");
        let deb2 = write_with_mtime(&project, &app, &out2, mtime).expect("second deb build");
        let bytes1 = std::fs::read(&deb1).unwrap();
        let bytes2 = std::fs::read(&deb2).unwrap();
        assert_eq!(bytes1, bytes2, "deb output must be bit-exact reproducible");

        // parse ar archive members
        assert!(bytes1.starts_with(b"!<arch>\n"));
        let mut cursor = 8usize;
        let mut ar_members: BTreeMap<String, Vec<u8>> = BTreeMap::new();
        while cursor < bytes1.len() {
            let hdr = &bytes1[cursor..cursor + 60];
            assert_eq!(&hdr[58..60], b"`\n");
            let name = std::str::from_utf8(&hdr[0..16]).unwrap().trim().to_string();
            let member_mtime: u64 = std::str::from_utf8(&hdr[16..28])
                .unwrap()
                .trim()
                .parse()
                .unwrap();
            assert_eq!(member_mtime, mtime);
            let size: usize = std::str::from_utf8(&hdr[48..58])
                .unwrap()
                .trim()
                .parse()
                .unwrap();
            cursor += 60;
            ar_members.insert(name, bytes1[cursor..cursor + size].to_vec());
            cursor += size + (size % 2);
        }
        assert_eq!(ar_members.get("debian-binary").unwrap(), b"2.0\n");

        let gunzip = |gz: &[u8]| -> Vec<u8> {
            // gzip header carries deterministic zero mtime and unix os byte
            assert_eq!(&gz[..10], &[0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 0, 3]);
            let mut child = Command::new("gzip")
                .args(["-dc"])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .expect("gzip binary available on linux");
            child.stdin.take().unwrap().write_all(gz).unwrap();
            let output = child.wait_with_output().unwrap();
            assert!(output.status.success(), "gzip -dc failed");
            output.stdout
        };

        let parse_tar = |tar_bytes: &[u8]| -> BTreeMap<String, (u8, u32, u64, String, Vec<u8>)> {
            let mut entries = BTreeMap::new();
            let mut off = 0usize;
            while off + 512 <= tar_bytes.len() {
                let hdr = &tar_bytes[off..off + 512];
                if hdr.iter().all(|&b| b == 0) {
                    break;
                }
                let name = std::str::from_utf8(&hdr[0..100])
                    .unwrap()
                    .trim_end_matches('\0');
                let prefix = std::str::from_utf8(&hdr[345..500])
                    .unwrap()
                    .trim_end_matches('\0');
                let full_path = if prefix.is_empty() {
                    name.to_string()
                } else {
                    format!("{prefix}/{name}")
                };
                let mode = u32::from_str_radix(
                    std::str::from_utf8(&hdr[100..108])
                        .unwrap()
                        .trim_end_matches('\0')
                        .trim(),
                    8,
                )
                .unwrap();
                let size = usize::from_str_radix(
                    std::str::from_utf8(&hdr[124..136])
                        .unwrap()
                        .trim_end_matches('\0')
                        .trim(),
                    8,
                )
                .unwrap();
                let entry_mtime = u64::from_str_radix(
                    std::str::from_utf8(&hdr[136..148])
                        .unwrap()
                        .trim_end_matches('\0')
                        .trim(),
                    8,
                )
                .unwrap();
                let kind = hdr[156];
                let link = std::str::from_utf8(&hdr[157..257])
                    .unwrap()
                    .trim_end_matches('\0')
                    .to_string();
                assert_eq!(&hdr[265..269], b"root");
                assert_eq!(&hdr[297..301], b"root");
                off += 512;
                let data = tar_bytes[off..off + size].to_vec();
                off += size.next_multiple_of(512);
                entries.insert(full_path, (kind, mode, entry_mtime, link, data));
            }
            entries
        };

        let control_entries = parse_tar(&gunzip(ar_members.get("control.tar.gz").unwrap()));
        let (_, ctrl_mode, ctrl_mtime, _, ctrl_bytes) = control_entries.get("./control").unwrap();
        assert_eq!(*ctrl_mode, 0o644);
        assert_eq!(*ctrl_mtime, mtime);
        let control_text = std::str::from_utf8(ctrl_bytes).unwrap();
        assert!(control_text.contains("Package: demo-app\n"));
        assert!(control_text.contains("Version: 1.2.3~beta.1\n"));
        assert!(control_text.contains("Depends: libc6 (>= 2.31), "));
        assert!(control_text.contains("Maintainer: Alice Priority: required <a@example.test>\n"));
        assert!(control_text.contains("Description: First line Injected: bad Second line\n"));
        assert!(!control_text.contains("\nPriority: required"));
        assert!(!control_text.contains("\nInjected:"));

        let data_entries = parse_tar(&gunzip(ar_members.get("data.tar.gz").unwrap()));
        assert_eq!(
            data_entries.get("./usr/lib/demo-app/demo_app").unwrap().1,
            0o755
        );
        assert_eq!(
            data_entries
                .get("./usr/lib/demo-app/assets/note.txt")
                .unwrap()
                .1,
            0o644
        );
        let link_entry = data_entries.get("./usr/bin/demo_app").unwrap();
        assert_eq!(link_entry.0, b'2');
        assert_eq!(link_entry.3, "../lib/demo-app/demo_app");
        let desktop_entry_node = data_entries
            .get("./usr/share/applications/dev.ceri.demo.desktop")
            .unwrap();
        assert_eq!(desktop_entry_node.1, 0o644);
        let desktop_text = std::str::from_utf8(&desktop_entry_node.4).unwrap();
        assert!(desktop_text.contains("Version=1.0\n"));
        assert!(desktop_text.contains("Exec=demo_app %U\n"));
        assert!(desktop_text.contains("StartupNotify=true\n"));
        assert!(desktop_text.contains("Categories=Utility;Development;\n"));
        assert!(desktop_text.contains("MimeType=text/plain;application/vnd.ceri+json;\n"));
        assert_eq!(
            data_entries
                .get("./usr/share/icons/hicolor/16x16/apps/dev.ceri.demo.png")
                .unwrap()
                .1,
            0o644
        );
        assert_eq!(
            data_entries
                .get("./usr/share/icons/hicolor/scalable/apps/dev.ceri.demo.svg")
                .unwrap()
                .1,
            0o644
        );

        // malformed SOURCE_DATE_EPOCH and duplicate icon dimensions are rejected
        assert!(resolve_mtime(Some("not-a-number")).is_err());
        assert!(resolve_mtime(Some("999999999999999")).is_err());
        let dup_project = Project {
            icons: vec![png_icon.clone(), png_icon],
            ..project
        };
        assert!(write_with_mtime(&dup_project, &app, &root.join("out3"), mtime).is_err());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn deb_rejects_empty_binary_symlinks_and_corrupt_or_symlinked_icons() {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root =
            std::env::temp_dir().join(format!("ceri-deb-edge-{}-{nonce}", std::process::id()));
        let app = root.join("app");
        let out = root.join("out");
        std::fs::create_dir_all(&app).unwrap();
        std::fs::create_dir_all(&out).unwrap();

        let png = root.join("ok.png");
        let rgba = [1u8, 2, 3, 255].repeat(16 * 16);
        std::fs::write(&png, ceri_engine::png_from_rgba(16, 16, &rgba)).unwrap();

        let base = Project {
            manifest: root.join("Cargo.toml"),
            target_directory: root.join("target"),
            identifier: "dev.ceri.debedge".into(),
            name: "DebEdge".into(),
            version: "1.0.0".into(),
            description: None,
            authors: Vec::new(),
            publisher: None,
            binary: "deb_edge".into(),
            icons: vec![png.clone()],
            resources: Vec::new(),
            sign_command: Vec::new(),
            mime_types: Vec::new(),
            url_schemes: Vec::new(),
            categories: Vec::new(),
            cargo_features: Vec::new(),
        };

        // empty main binary fails cleanly
        std::fs::write(app.join("deb_edge"), b"").unwrap();
        assert!(write_with_mtime(&base, &app, &out, 1_700_000_000).is_err());

        // symlinked icon fails cleanly
        std::fs::write(app.join("deb_edge"), b"\x7fELFpayload").unwrap();
        let sym_icon = root.join("link.png");
        std::os::unix::fs::symlink(&png, &sym_icon).unwrap();
        let sym_icon_proj = Project {
            icons: vec![sym_icon],
            ..base.clone()
        };
        assert!(write_with_mtime(&sym_icon_proj, &app, &out, 1_700_000_000).is_err());

        // corrupt svg icon fails cleanly
        let bad_svg = root.join("bad.svg");
        std::fs::write(&bad_svg, b"<html>not svg</html>").unwrap();
        let bad_svg_proj = Project {
            icons: vec![bad_svg],
            ..base.clone()
        };
        assert!(write_with_mtime(&bad_svg_proj, &app, &out, 1_700_000_000).is_err());

        // symlink inside app tree fails cleanly
        let sym_asset = app.join("escape.txt");
        std::os::unix::fs::symlink(&png, &sym_asset).unwrap();
        assert!(write_with_mtime(&base, &app, &out, 1_700_000_000).is_err());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn deb_signed_package_verifies_offline_and_rejects_tampering() {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root =
            std::env::temp_dir().join(format!("ceri-deb-sign-{}-{nonce}", std::process::id()));
        let app = root.join("app");
        let out = root.join("out");
        std::fs::create_dir_all(app.join("assets")).unwrap();
        std::fs::create_dir_all(&out).unwrap();

        let project = Project {
            manifest: root.join("Cargo.toml"),
            target_directory: root.join("target"),
            identifier: "dev.ceri.debsigned".into(),
            name: "DebSigned".into(),
            version: "3.0.0".into(),
            description: Some("Signed deb test".into()),
            authors: vec!["Ada <ada@example.test>".into()],
            publisher: None,
            binary: "deb_signed".into(),
            icons: Vec::new(),
            resources: Vec::new(),
            sign_command: Vec::new(),
            mime_types: Vec::new(),
            url_schemes: Vec::new(),
            categories: Vec::new(),
            cargo_features: Vec::new(),
        };
        std::fs::write(app.join("deb_signed"), b"\x7fELF_SIGNED_PAYLOAD").unwrap();
        std::fs::write(app.join("assets/data.txt"), b"hello-deb").unwrap();

        let seed = [0x77u8; 32];
        let pub_key = super::super::sign::ed25519_public_key(&seed);
        super::super::sign::sign_app_manifest(
            &app,
            &project.identifier,
            &project.version,
            &project.binary,
            &seed,
        )
        .expect("sign deb manifest");

        let deb_path = write_with_mtime(&project, &app, &out, 1_700_000_000).expect("write deb");
        let deb_bytes = std::fs::read(&deb_path).unwrap();
        let mut cursor = 8usize;
        let mut data_gz = None;
        while cursor + 60 <= deb_bytes.len() {
            let name = std::str::from_utf8(&deb_bytes[cursor..cursor + 16])
                .unwrap()
                .trim_end();
            let size: usize = std::str::from_utf8(&deb_bytes[cursor + 48..cursor + 58])
                .unwrap()
                .trim()
                .parse()
                .unwrap();
            cursor += 60;
            if name == "data.tar.gz" {
                data_gz = Some(deb_bytes[cursor..cursor + size].to_vec());
                break;
            }
            cursor += size + (size % 2);
        }
        let gz = data_gz.expect("data.tar.gz");
        let mut child = std::process::Command::new("gzip")
            .args(["-dc"])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .expect("gzip binary available on linux");
        std::io::Write::write_all(&mut child.stdin.take().unwrap(), &gz).unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(output.status.success(), "gzip -dc failed");
        let tar = output.stdout;
        let prefix = "./usr/lib/deb-signed/";
        let mut unpacked = BTreeMap::new();
        let mut off = 0usize;
        while off + 512 <= tar.len() {
            let hdr = &tar[off..off + 512];
            if hdr.iter().all(|&b| b == 0) {
                break;
            }
            let name = std::str::from_utf8(&hdr[0..100])
                .unwrap()
                .trim_end_matches('\0');
            let size = usize::from_str_radix(
                std::str::from_utf8(&hdr[124..136])
                    .unwrap()
                    .trim_end_matches('\0')
                    .trim(),
                8,
            )
            .unwrap();
            let kind = hdr[156];
            off += 512;
            let data = tar[off..off + size].to_vec();
            off += size.next_multiple_of(512);
            if kind == b'0'
                && let Some(rel) = name.strip_prefix(prefix)
            {
                unpacked.insert(rel.to_string(), data);
            }
        }
        let verified = super::super::sign::verify_manifest_signature_entries(&unpacked, &pub_key)
            .expect("deb signed manifest verifies");
        assert_eq!(verified.manifest.files.len(), 2);

        // tampered payload inside deb fails offline verification
        let mut tampered = unpacked;
        tampered.get_mut("assets/data.txt").unwrap()[0] ^= 0x01;
        assert!(
            super::super::sign::verify_manifest_signature_entries(&tampered, &pub_key).is_err()
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn assert_deb_signature_tamper_rejection(
        deb_bytes: &[u8],
        deb_path: &Path,
        sig_path: &Path,
        pub_key: &[u8; 32],
    ) {
        let wrong_pk = super::super::sign::ed25519_public_key(&[0x19u8; 32]);
        assert!(verify_embedded_signature(deb_bytes, &wrong_pk).is_err());
        assert!(
            super::super::sign::verify_artifact_signature(deb_path, sig_path, &wrong_pk).is_err()
        );

        // flipping a byte inside the core deb stream invalidates the embedded signature
        let mut tampered_core = deb_bytes.to_vec();
        tampered_core[68] ^= 0x01;
        assert!(verify_embedded_signature(&tampered_core, pub_key).is_err());

        // flipping a byte inside the embedded _ceri.sig payload fails verification
        let mut tampered_sig = deb_bytes.to_vec();
        let last = tampered_sig.len() - 4;
        tampered_sig[last] ^= 0x04;
        assert!(verify_embedded_signature(&tampered_sig, pub_key).is_err());

        // trailing garbage after _ceri.sig is rejected
        let mut trailing = deb_bytes.to_vec();
        trailing.extend_from_slice(b"EXTRA");
        assert!(verify_embedded_signature(&trailing, pub_key).is_err());

        // tampered detached .deb.sig metadata fails offline verification
        let orig_sig = std::fs::read(sig_path).unwrap();
        let mutated_sig = String::from_utf8(orig_sig.clone())
            .unwrap()
            .replace("3.1.0", "3.1.1");
        std::fs::write(sig_path, mutated_sig).unwrap();
        assert!(
            super::super::sign::verify_artifact_signature(deb_path, sig_path, pub_key).is_err()
        );
        std::fs::write(sig_path, orig_sig).unwrap();
        assert!(super::super::sign::verify_artifact_signature(deb_path, sig_path, pub_key).is_ok());
    }

    #[test]
    fn deb_embedded_and_detached_signatures_are_deterministic_and_reject_tampering() {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root =
            std::env::temp_dir().join(format!("ceri-deb-detached-{}-{nonce}", std::process::id()));
        let app = root.join("app");
        let out1 = root.join("out1");
        let out2 = root.join("out2");
        std::fs::create_dir_all(app.join("assets")).unwrap();
        std::fs::create_dir_all(&out1).unwrap();
        std::fs::create_dir_all(&out2).unwrap();

        let project = Project {
            manifest: root.join("Cargo.toml"),
            target_directory: root.join("target"),
            identifier: "dev.ceri.debdetached".into(),
            name: "DebDetached".into(),
            version: "3.1.0".into(),
            description: Some("Deterministic signed deb".into()),
            authors: vec!["Ada <ada@example.test>".into()],
            publisher: None,
            binary: "deb_detached".into(),
            icons: Vec::new(),
            resources: Vec::new(),
            sign_command: Vec::new(),
            mime_types: vec!["text/plain".into()],
            url_schemes: Vec::new(),
            categories: vec!["Utility".into()],
            cargo_features: Vec::new(),
        };
        std::fs::write(app.join("deb_detached"), b"\x7fELF_DEB_DETACHED").unwrap();
        std::fs::write(app.join("assets/info.txt"), b"deterministic-deb").unwrap();

        let seed = [0x61u8; 32];
        let pub_key = super::super::sign::ed25519_public_key(&seed);
        let mtime = 1_700_000_000u64;
        super::super::sign::sign_app_manifest(
            &app,
            &project.identifier,
            &project.version,
            &project.binary,
            &seed,
        )
        .expect("sign deb manifest");

        let deb1 = write_with_mtime_and_seed(&project, &app, &out1, mtime, Some(&seed))
            .expect("write signed deb 1");
        let deb2 = write_with_mtime_and_seed(&project, &app, &out2, mtime, Some(&seed))
            .expect("write signed deb 2");
        let bytes1 = std::fs::read(&deb1).unwrap();
        let bytes2 = std::fs::read(&deb2).unwrap();
        assert_eq!(
            bytes1, bytes2,
            "signed deb with embedded .sig must be reproducible"
        );

        let (sig1_path, env1) = super::super::sign::sign_artifact_detached(
            &deb1,
            &project.identifier,
            &project.version,
            Some(mtime),
            &seed,
        )
        .expect("write detached deb sig 1");
        let (sig2_path, env2) = super::super::sign::sign_artifact_detached(
            &deb2,
            &project.identifier,
            &project.version,
            Some(mtime),
            &seed,
        )
        .expect("write detached deb sig 2");
        assert_eq!(env1, env2);
        assert_eq!(
            std::fs::read(&sig1_path).unwrap(),
            std::fs::read(&sig2_path).unwrap(),
            "detached deb .sig must be byte-exact reproducible"
        );

        let embedded =
            verify_embedded_signature(&bytes1, &pub_key).expect("embedded deb _ceri.sig verifies");
        assert_eq!(embedded.envelope.source_date_epoch, Some(mtime));
        assert_eq!(embedded.envelope.identifier, project.identifier);
        assert_eq!(embedded.envelope.app_version, project.version);

        let detached = super::super::sign::verify_artifact_signature(&deb1, &sig1_path, &pub_key)
            .expect("detached deb .sig verifies");
        assert_eq!(detached.envelope.size, bytes1.len() as u64);

        // unsigned deb must fail embedded signature check
        let out_unsigned = root.join("unsigned");
        std::fs::create_dir_all(&out_unsigned).unwrap();
        let unsigned_deb = write_with_mtime(&project, &app, &out_unsigned, mtime).unwrap();
        assert!(
            verify_embedded_signature(&std::fs::read(&unsigned_deb).unwrap(), &pub_key).is_err()
        );

        // confirm dpkg-deb accepts the extra _ceri.sig member cleanly when installed
        if let Ok(output) = std::process::Command::new("dpkg-deb")
            .args(["--info"])
            .arg(&deb1)
            .output()
        {
            assert!(
                output.status.success(),
                "dpkg-deb --info rejected signed deb: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }

        assert_deb_signature_tamper_rejection(&bytes1, &deb1, &sig1_path, &pub_key);

        let _ = std::fs::remove_dir_all(&root);
    }
}
