mod archive;
#[cfg(target_os = "linux")]
mod deb;
mod macos;
#[cfg(target_os = "windows")]
mod setup;
mod sign;
mod verify;

use serde::Deserialize;
use std::{
    collections::{BTreeMap, BTreeSet},
    env,
    error::Error,
    ffi::{OsStr, OsString},
    io,
    path::{Component, Path, PathBuf},
    process::{Command, ExitCode},
};

const MAX_BUNDLE_FILES: usize = 4096;
const MAX_BUNDLE_TOTAL_BYTES: u64 = 512 * 1024 * 1024;

const HELP: &str = "Usage: ceri_bundle [--debug] [--project PATH] [--output PATH] [--sign-key PATH]\n\
       ceri_bundle --verify ARTIFACT [--public-key PATH] [--sig PATH]\n\
       ceri_bundle --normalize ARCHIVE --output PATH\n\
\n\
Build a ceri app and package it: an app folder, and beside it a per-user setup\n\
executable on Windows or a Debian package on Linux. The project folder holds the\n\
app's Cargo.toml and its ceri.json.\n\
\n\
Options:\n\
  -p, --project PATH       App project, defaults to the current directory\n\
  -o, --output PATH        Bundle destination, defaults to ./dist\n\
      --sign-key PATH      Ed25519 32-byte raw or 64-hex seed for manifest, sbom, embedded, and detached .sig\n\
      --debug              Build the debug profile instead of release\n\
      --verify ARTIFACT    Verify SBOM/SHA-256, deep payload hashes, and Ed25519 signatures on .deb, .app, .tar.gz, .zip, .AppImage, or setup.exe\n\
      --public-key PATH    Trusted Ed25519 32-byte raw or 64-hex public key for --verify\n\
      --sig PATH           Explicit detached .sig path for --verify (defaults to <ARTIFACT>.sig if present)\n\
      --normalize ARCHIVE  Deterministically normalize a .zip, .tar.gz, or .AppImage using SOURCE_DATE_EPOCH\n\
  -h, --help               Show this help\n";

#[derive(Debug, Eq, PartialEq)]
struct Options {
    output: PathBuf,
    project: PathBuf,
    release: bool,
    sign_key: Option<PathBuf>,
}

#[derive(Debug, Eq, PartialEq)]
struct VerifyOptions {
    artifact: PathBuf,
    public_key: Option<PathBuf>,
    sig: Option<PathBuf>,
}

#[derive(Debug, Eq, PartialEq)]
struct NormalizeOptions {
    input: PathBuf,
    output: PathBuf,
}

#[derive(Debug, Eq, PartialEq)]
enum Action {
    Bundle(Options),
    Verify(VerifyOptions),
    Normalize(NormalizeOptions),
    Help,
}

// what an app's ceri.json says about it; the rest comes from its Cargo.toml
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Config {
    identifier: String,
    name: Option<String>,
    binary: Option<String>,
    publisher: Option<String>,
    #[serde(default)]
    icons: Vec<PathBuf>,
    #[serde(default)]
    resources: BTreeMap<PathBuf, PathBuf>,
    #[serde(default)]
    sign_command: Vec<String>,
    #[serde(default)]
    mime_types: Vec<String>,
    // the schemes the app takes with deep_link_scheme, which macos reads from its bundle
    #[serde(default)]
    url_schemes: Vec<String>,
    #[serde(default)]
    categories: Vec<String>,
    // parts of the engine the app is built with or without: webgpu, media, webcodecs and
    // the mimalloc allocator
    engine: Option<BTreeMap<String, bool>>,
}

#[derive(Deserialize)]
struct Metadata {
    packages: Vec<Package>,
    target_directory: PathBuf,
}

#[derive(Deserialize)]
struct Package {
    name: String,
    version: String,
    description: Option<String>,
    #[serde(default)]
    authors: Vec<String>,
    manifest_path: PathBuf,
    targets: Vec<Target>,
    #[serde(default)]
    dependencies: Vec<Dependency>,
}

#[derive(Deserialize)]
struct Dependency {
    name: String,
    uses_default_features: bool,
}

#[derive(Deserialize)]
struct Target {
    name: String,
    kind: Vec<String>,
}

#[derive(Clone)]
struct Project {
    manifest: PathBuf,
    target_directory: PathBuf,
    identifier: String,
    name: String,
    version: String,
    description: Option<String>,
    // the .deb names its maintainer from these
    #[cfg_attr(not(target_os = "linux"), expect(dead_code))]
    authors: Vec<String>,
    publisher: Option<String>,
    binary: String,
    icons: Vec<PathBuf>,
    resources: Vec<(PathBuf, PathBuf)>,
    sign_command: Vec<String>,
    #[cfg_attr(
        not(any(target_os = "linux", target_os = "macos", test)),
        allow(dead_code)
    )]
    mime_types: Vec<String>,
    #[cfg_attr(not(any(target_os = "macos", test)), allow(dead_code))]
    url_schemes: Vec<String>,
    #[cfg_attr(not(target_os = "linux"), expect(dead_code))]
    categories: Vec<String>,
    // what cargo is told beyond the binary to build
    cargo_features: Vec<String>,
}

// the parts of the engine an app may leave out, each a feature of the ceri package
const ENGINE_PARTS: [&str; 4] = ["mimalloc", "webgpu", "media", "webcodecs"];

// the cargo arguments that build the app with the parts of the engine its ceri.json keeps;
// cargo can add to a dependency's features but not take its defaults away, so the app's own
// manifest has to depend on ceri without them
fn engine_features(
    engine: Option<&BTreeMap<String, bool>>,
    package: &str,
    ceri_uses_defaults: Option<bool>,
) -> Result<Vec<String>, String> {
    let Some(engine) = engine else {
        return Ok(Vec::new());
    };
    if let Some(unknown) = engine
        .keys()
        .find(|part| !ENGINE_PARTS.contains(&part.as_str()))
    {
        return Err(format!(
            "ceri.json: engine has no part {unknown}, only {}",
            ENGINE_PARTS.join(", ")
        ));
    }
    let kept = |part: &str| engine.get(part).copied().unwrap_or(true);
    if kept("webcodecs") && !kept("media") {
        return Err("ceri.json: engine.webcodecs needs engine.media".to_string());
    }
    // the runtime packaged as it is carries the parts as features of its own
    let own = package == "ceri";
    if !own && ceri_uses_defaults != Some(false) {
        return Err(
            "ceri.json: engine needs the app's Cargo.toml to depend on ceri with default-features = false"
                .to_string(),
        );
    }
    let features: Vec<String> = ENGINE_PARTS
        .iter()
        .filter(|part| kept(part))
        .map(|part| match own {
            true => part.to_string(),
            false => format!("ceri/{part}"),
        })
        .collect();
    let mut arguments = Vec::new();
    if own {
        arguments.push("--no-default-features".to_string());
    }
    if !features.is_empty() {
        arguments.push("--features".to_string());
        arguments.push(features.join(","));
    }
    Ok(arguments)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct BundleManifestSummary {
    file_count: usize,
    total_bytes: u64,
    executable_bytes: u64,
}

fn main() -> ExitCode {
    #[cfg(target_os = "windows")]
    if let Some(code) = setup::run_packed() {
        return code;
    }
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("ceri_bundle: {error}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<(), Box<dyn Error>> {
    match parse_args(env::args_os().skip(1))? {
        Action::Help => {
            print!("{HELP}");
            Ok(())
        }
        Action::Verify(verify_opts) => {
            let line = run_verify(&verify_opts)?;
            println!("{line}");
            Ok(())
        }
        Action::Normalize(norm_opts) => {
            let line = run_normalize(&norm_opts)?;
            println!("{line}");
            Ok(())
        }
        Action::Bundle(options) => run_bundle(options),
    }
}

fn run_verify(options: &VerifyOptions) -> Result<String, Box<dyn Error>> {
    let report = verify::verify_artifact_path(
        &options.artifact,
        options.public_key.as_deref(),
        options.sig.as_deref(),
    )?;
    Ok(format!(
        "verified {} {} {} sha256={} payload_sha256={} public_key={} key_id={} detached={} embedded={} manifest={} sbom={} deep_payload={} files={}",
        report.kind.as_str(),
        report.identifier,
        report.app_version,
        report.artifact_sha256,
        report.payload_sha256,
        sign::hex_encode(&report.public_key),
        report.key_id,
        report.detached_verified,
        report.embedded_verified,
        report.manifest_verified,
        report.sbom_verified,
        report.deep_payload_verified,
        report.file_count,
    ))
}

fn run_normalize(options: &NormalizeOptions) -> Result<String, Box<dyn Error>> {
    let mtime =
        sign::parse_source_date_epoch(env::var("SOURCE_DATE_EPOCH").ok().as_deref())?.unwrap_or(0);
    let (kind, sha256) = archive::normalize_artifact_file(&options.input, &options.output, mtime)?;
    Ok(format!(
        "normalized {} {} sha256={} mtime={}",
        kind,
        options.output.display(),
        sha256,
        mtime,
    ))
}

#[cfg_attr(debug_assertions, inline(never))]
fn run_bundle(options: Options) -> Result<(), Box<dyn Error>> {
    let project = Project::load(&options.project)?;
    let output = prepare_output(&options.output)?;
    let built = build(&project, options.release)?;
    let app = output.join("app");
    std::fs::create_dir(&app)?;
    let executable = app.join(executable_name(&project.binary));
    std::fs::copy(&built, &executable)?;
    for (source, destination) in &project.resources {
        let destination = app.join(destination);
        if let Some(parent) = destination.parent() {
            std::fs::create_dir_all(parent)?;
        }
        if source.is_dir() {
            copy_tree(source, &destination)?;
        } else {
            std::fs::copy(source, &destination)?;
        }
    }
    project.sign(&executable)?;
    verify_bundle_manifest(&app, &executable_name(&project.binary))?;
    let source_date_epoch =
        sign::parse_source_date_epoch(env::var("SOURCE_DATE_EPOCH").ok().as_deref())?;
    let sign_seed = match &options.sign_key {
        Some(key_path) => {
            let seed = sign::load_signing_seed(key_path)?;
            sign::sign_app_manifest(
                &app,
                &project.identifier,
                &project.version,
                &executable_name(&project.binary),
                &seed,
            )?;
            Some(seed)
        }
        None => None,
    };
    println!("{}", executable.display());
    #[cfg(target_os = "windows")]
    {
        let artifact = setup::write(&project, &app, &output, sign_seed.as_ref())?;
        println!("{}", artifact.display());
        if let Some(seed) = &sign_seed {
            let (sig_path, _) = sign::sign_artifact_detached(
                &artifact,
                &project.identifier,
                &project.version,
                source_date_epoch,
                seed,
            )?;
            println!("{}", sig_path.display());
        }
    }
    #[cfg(target_os = "linux")]
    {
        let artifact = deb::write(&project, &app, &output, sign_seed.as_ref())?;
        println!("{}", artifact.display());
        if let Some(seed) = &sign_seed {
            let (sig_path, _) = sign::sign_artifact_detached(
                &artifact,
                &project.identifier,
                &project.version,
                source_date_epoch,
                seed,
            )?;
            println!("{}", sig_path.display());
        }
    }
    #[cfg(target_os = "macos")]
    {
        let app_dir = macos::write(&project, &app, &output, sign_seed.as_ref())?;
        println!("{}", app_dir.display());
        if let Some(seed) = &sign_seed {
            let archive = macos::archive_path(&project, &output);
            let (sig_path, _) = sign::sign_artifact_detached(
                &archive,
                &project.identifier,
                &project.version,
                source_date_epoch,
                seed,
            )?;
            println!("{}", sig_path.display());
        }
    }
    Ok(())
}

fn parse_args(args: impl IntoIterator<Item = OsString>) -> io::Result<Action> {
    let mut output = None;
    let mut project = None;
    let mut sign_key = None;
    let mut verify_artifact = None;
    let mut normalize_input = None;
    let mut public_key = None;
    let mut sig_path = None;
    let mut release = true;
    let mut saw_debug = false;
    let mut args = args.into_iter();

    while let Some(argument) = args.next() {
        let slot = match argument.to_str() {
            Some("-h" | "--help") => return Ok(Action::Help),
            Some("--debug") => {
                release = false;
                saw_debug = true;
                continue;
            }
            Some("-o" | "--output") => &mut output,
            Some("-p" | "--project") => &mut project,
            Some("--sign-key") => &mut sign_key,
            Some("--verify") => &mut verify_artifact,
            Some("--normalize") => &mut normalize_input,
            Some("--public-key") => &mut public_key,
            Some("--sig") => &mut sig_path,
            _ => {
                return Err(invalid_input(format!(
                    "unknown argument {}",
                    argument.to_string_lossy()
                )));
            }
        };
        let flag = argument.to_string_lossy();
        if slot.is_some() {
            return Err(invalid_input(format!("{flag} may only be passed once")));
        }
        let value = args
            .next()
            .ok_or_else(|| invalid_input(format!("{flag} requires a path")))?;
        *slot = Some(PathBuf::from(value));
    }

    if let Some(input) = normalize_input {
        if verify_artifact.is_some()
            || project.is_some()
            || sign_key.is_some()
            || public_key.is_some()
            || sig_path.is_some()
            || saw_debug
        {
            return Err(invalid_input(
                "--normalize cannot be combined with --verify, --project, --sign-key, --public-key, --sig, or --debug",
            ));
        }
        let output = output.ok_or_else(|| invalid_input("--normalize requires --output <path>"))?;
        return Ok(Action::Normalize(NormalizeOptions { input, output }));
    }

    if let Some(artifact) = verify_artifact {
        if output.is_some() || project.is_some() || sign_key.is_some() || saw_debug {
            return Err(invalid_input(
                "--verify cannot be combined with --project, --output, --sign-key, or --debug",
            ));
        }
        return Ok(Action::Verify(VerifyOptions {
            artifact,
            public_key,
            sig: sig_path,
        }));
    }
    if public_key.is_some() || sig_path.is_some() {
        return Err(invalid_input(
            "--public-key and --sig require --verify <artifact>",
        ));
    }

    Ok(Action::Bundle(Options {
        output: output.unwrap_or_else(|| PathBuf::from("dist")),
        project: project.unwrap_or_else(|| PathBuf::from(".")),
        release,
        sign_key,
    }))
}

fn invalid_input(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message.into())
}

impl Project {
    fn load(root: &Path) -> Result<Self, Box<dyn Error>> {
        // absolute rather than canonical paths, since tools like signtool may not take the
        // verbatim form canonicalize gives on windows
        let root = std::path::absolute(root)?;
        let manifest = root.join("Cargo.toml");
        let canonical = manifest.canonicalize()?;
        let config_path = root.join("ceri.json");
        let config = std::fs::read(&config_path)
            .map_err(|error| format!("cannot read {}: {error}", config_path.display()))?;
        let config: Config = serde_json::from_slice(&config)
            .map_err(|error| format!("{}: {error}", config_path.display()))?;

        let metadata = Command::new(cargo())
            .args([
                "metadata",
                "--no-deps",
                "--format-version",
                "1",
                "--manifest-path",
            ])
            .arg(&manifest)
            .output()?;
        if !metadata.status.success() {
            return Err(format!(
                "cargo metadata failed: {}",
                String::from_utf8_lossy(&metadata.stderr).trim()
            )
            .into());
        }
        let metadata: Metadata = serde_json::from_slice(&metadata.stdout)?;
        let package = metadata
            .packages
            .into_iter()
            .find(|package| package.manifest_path.canonicalize().ok().as_ref() == Some(&canonical))
            .ok_or("the project's Cargo.toml has no [package]")?;

        let binaries: Vec<_> = package
            .targets
            .iter()
            .filter(|target| target.kind.iter().any(|kind| kind == "bin"))
            .map(|target| target.name.as_str())
            .collect();
        let binary = match (config.binary, binaries.as_slice()) {
            (Some(binary), _) if binaries.contains(&binary.as_str()) => binary,
            (Some(binary), _) => return Err(format!("the package has no binary {binary}").into()),
            (None, [binary]) => binary.to_string(),
            (None, _) => {
                return Err(
                    "the package has more than one binary, so ceri.json names one as \"binary\""
                        .into(),
                );
            }
        };

        check_identifier(&config.identifier)?;
        let name = config.name.unwrap_or_else(|| package.name.clone());
        check_name(&name)?;
        for mime in &config.mime_types {
            check_mime_type(mime)?;
        }
        for scheme in &config.url_schemes {
            check_url_scheme(scheme)?;
        }
        for category in &config.categories {
            check_category(category)?;
        }
        let publisher = config.publisher.or_else(|| {
            let author = package.authors.first()?;
            Some(
                author
                    .split('<')
                    .next()
                    .unwrap_or(author)
                    .trim()
                    .to_string(),
            )
        });
        let resources = validate_resource_entries(&root, &binary, &config.resources)?;
        let cargo_features = engine_features(
            config.engine.as_ref(),
            &package.name,
            package
                .dependencies
                .iter()
                .find(|dependency| dependency.name == "ceri")
                .map(|dependency| dependency.uses_default_features),
        )?;

        Ok(Self {
            manifest,
            target_directory: metadata.target_directory,
            identifier: config.identifier,
            name,
            version: package.version,
            description: package.description,
            authors: package.authors,
            publisher,
            binary,
            icons: config.icons.iter().map(|icon| root.join(icon)).collect(),
            resources,
            sign_command: config.sign_command,
            mime_types: config.mime_types,
            url_schemes: config.url_schemes,
            categories: config.categories,
            cargo_features,
        })
    }

    #[cfg(target_os = "windows")]
    fn icon(&self, extension: &str) -> Option<&Path> {
        self.icons
            .iter()
            .find(|icon| {
                icon.extension()
                    .is_some_and(|found| found.eq_ignore_ascii_case(extension))
            })
            .map(PathBuf::as_path)
    }

    // the sign command runs on each executable the bundle ships, with {file} standing for it
    fn sign(&self, file: &Path) -> Result<(), Box<dyn Error>> {
        let Some((program, arguments)) = self.sign_command.split_first() else {
            return Ok(());
        };
        let status = Command::new(program)
            .args(arguments.iter().map(|argument| match argument.as_str() {
                "{file}" => file.as_os_str(),
                other => OsStr::new(other),
            }))
            .status()?;
        match status.success() {
            true => Ok(()),
            false => Err(format!("the sign command failed on {}", file.display()).into()),
        }
    }
}

fn is_windows_reserved_name(segment: &str) -> bool {
    let trimmed = segment.trim_end_matches(['.', ' ']);
    let stem = trimmed.split('.').next().unwrap_or(trimmed);
    let upper = stem.to_ascii_uppercase();
    matches!(
        upper.as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    )
}

// the same rule the runtime holds the identifier to, since it names folders and registry keys
fn check_identifier(identifier: &str) -> Result<(), String> {
    let usable = !identifier.is_empty()
        && identifier.len() <= 128
        && !identifier.starts_with('.')
        && !identifier.ends_with('.')
        && !identifier.contains("..")
        && !is_windows_reserved_name(identifier)
        && identifier
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || "._-".contains(character));
    match usable {
        true => Ok(()),
        false => Err(format!(
            "the identifier {identifier:?} must be letters, digits, dots, hyphens and underscores"
        )),
    }
}

// the name becomes the install folder and the start menu entry
fn check_name(name: &str) -> Result<(), String> {
    let usable = !name.trim().is_empty()
        && name.len() <= 128
        && !name.starts_with(' ')
        && !name.ends_with(['.', ' '])
        && !is_windows_reserved_name(name)
        && !name
            .chars()
            .any(|character| character.is_control() || "<>:\"/\\|?*".contains(character));
    match usable {
        true => Ok(()),
        false => Err(format!(
            "the name {name:?} cannot hold control characters, <>:\"/\\|?*, reserved names, or end in a dot or space"
        )),
    }
}

fn check_mime_type(mime: &str) -> Result<(), String> {
    let is_token = |part: &str| {
        !part.is_empty()
            && part
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'+' | b'-' | b'_'))
    };
    let valid = mime.len() <= 127
        && mime
            .split_once('/')
            .is_some_and(|(kind, sub)| !sub.contains('/') && is_token(kind) && is_token(sub));
    match valid {
        true => Ok(()),
        false => Err(format!(
            "invalid mime type {mime:?}; expected type/subtype token"
        )),
    }
}

fn check_url_scheme(scheme: &str) -> Result<(), String> {
    let usable = scheme.len() >= 2
        && scheme.starts_with(|c: char| c.is_ascii_lowercase())
        && scheme
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '+' | '-' | '.'));
    match usable {
        true => Ok(()),
        false => Err(format!(
            "the url scheme {scheme:?} must be a lowercase letter, then lowercase letters, digits, +, - and ."
        )),
    }
}

fn check_category(category: &str) -> Result<(), String> {
    let valid = !category.is_empty()
        && category.len() <= 64
        && category
            .bytes()
            .next()
            .is_some_and(|first| first.is_ascii_alphabetic())
        && category
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-');
    match valid {
        true => Ok(()),
        false => Err(format!(
            "invalid desktop category {category:?}; expected ascii letters, digits, and hyphens"
        )),
    }
}

fn check_relative_bundle_path(path: &Path) -> Result<String, String> {
    let mut parts = Vec::new();
    for component in path.components() {
        let Component::Normal(segment) = component else {
            return Err(format!(
                "path {} must be relative without traversal or root prefixes",
                path.display()
            ));
        };
        let Some(text) = segment.to_str() else {
            return Err(format!("path {} must be valid utf-8", path.display()));
        };
        if text.is_empty()
            || text.ends_with(['.', ' '])
            || is_windows_reserved_name(text)
            || text
                .chars()
                .any(|c| c.is_control() || "<>:\"/\\|?*".contains(c))
        {
            return Err(format!("path segment {text:?} is not portable across oses"));
        }
        parts.push(text);
    }
    if parts.is_empty() {
        return Err("bundle path cannot be empty".to_string());
    }
    Ok(parts.join("/"))
}

fn validate_resource_entries(
    root: &Path,
    binary: &str,
    entries: &BTreeMap<PathBuf, PathBuf>,
) -> Result<Vec<(PathBuf, PathBuf)>, String> {
    let binary_file = executable_name(binary).to_ascii_lowercase();
    let mut seen = BTreeSet::new();
    let mut out = Vec::with_capacity(entries.len());
    for (source, destination) in entries {
        if source.is_absolute()
            || source
                .components()
                .any(|component| matches!(component, Component::ParentDir))
        {
            return Err(format!(
                "resource source {} must stay inside the project directory",
                source.display()
            ));
        }
        let normalized_dest = check_relative_bundle_path(destination)?;
        let lower = normalized_dest.to_ascii_lowercase();
        if lower == binary_file {
            return Err(format!(
                "resource destination {normalized_dest} collides with main executable"
            ));
        }
        if sign::is_signature_metadata_file(&normalized_dest) {
            return Err(format!(
                "resource destination {normalized_dest} is reserved for manifest signatures"
            ));
        }
        if !seen.insert(lower) {
            return Err(format!(
                "duplicate case-insensitive resource destination {normalized_dest}"
            ));
        }
        out.push((root.join(source), destination.clone()));
    }
    Ok(out)
}

fn verify_bundle_manifest(app: &Path, executable: &str) -> Result<BundleManifestSummary, String> {
    verify_bundle_manifest_with_limits(app, executable, MAX_BUNDLE_FILES, MAX_BUNDLE_TOTAL_BYTES)
}

fn verify_bundle_manifest_with_limits(
    app: &Path,
    executable: &str,
    max_files: usize,
    max_total_bytes: u64,
) -> Result<BundleManifestSummary, String> {
    let files = app_files(app).map_err(|error| error.to_string())?;
    if files.is_empty() {
        return Err("bundle app directory contains no files".to_string());
    }
    if files.len() > max_files {
        return Err(format!(
            "bundle contains {} files, exceeding {max_files} limit",
            files.len()
        ));
    }
    let mut seen = BTreeSet::new();
    let mut total_bytes: u64 = 0;
    let mut executable_bytes: Option<u64> = None;
    for (relative, full_path) in &files {
        if relative.contains('\\') {
            return Err(format!("bundle entry {relative:?} contains a backslash"));
        }
        check_relative_bundle_path(Path::new(relative))?;
        let lower = relative.to_ascii_lowercase();
        if !seen.insert(lower) {
            return Err(format!(
                "bundle contains duplicate case-insensitive path {relative}"
            ));
        }
        let meta = std::fs::symlink_metadata(full_path)
            .map_err(|error| format!("cannot stat {}: {error}", full_path.display()))?;
        if meta.file_type().is_symlink() || !meta.file_type().is_file() {
            return Err(format!(
                "bundle entry {} must be a regular file",
                full_path.display()
            ));
        }
        let len = meta.len();
        total_bytes = total_bytes
            .checked_add(len)
            .ok_or_else(|| "bundle total size overflow".to_string())?;
        if total_bytes > max_total_bytes {
            return Err(format!(
                "bundle size {total_bytes} exceeds {max_total_bytes} byte limit"
            ));
        }
        if relative.eq_ignore_ascii_case(executable) {
            executable_bytes = Some(len);
        }
    }
    let executable_bytes = executable_bytes
        .ok_or_else(|| format!("bundle manifest is missing main executable {executable}"))?;
    if executable_bytes == 0 {
        return Err(format!("main executable {executable} is empty"));
    }
    Ok(BundleManifestSummary {
        file_count: files.len(),
        total_bytes,
        executable_bytes,
    })
}

#[cfg_attr(
    not(any(target_os = "linux", target_os = "macos", test)),
    allow(dead_code)
)]
fn read_regular_file_bounded(path: &Path, max_bytes: u64, label: &str) -> Result<Vec<u8>, String> {
    let meta = std::fs::symlink_metadata(path)
        .map_err(|error| format!("cannot stat {label} {}: {error}", path.display()))?;
    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
        return Err(format!(
            "{label} {} must be a regular file (symlinks are not allowed)",
            path.display()
        ));
    }
    if meta.len() > max_bytes {
        return Err(format!(
            "{label} {} size {} exceeds {max_bytes} byte limit",
            path.display(),
            meta.len()
        ));
    }
    std::fs::read(path).map_err(|error| format!("cannot read {label} {}: {error}", path.display()))
}

fn cargo() -> OsString {
    env::var_os("CARGO").unwrap_or_else(|| OsString::from("cargo"))
}

fn prepare_output(requested: &Path) -> io::Result<PathBuf> {
    std::fs::create_dir_all(requested)?;
    let output = std::path::absolute(requested)?;
    if output.canonicalize()?.parent().is_none() {
        return Err(invalid_input(
            "the bundle destination cannot be a filesystem root",
        ));
    }

    let working_directory = env::current_dir()?.canonicalize()?;
    if output.canonicalize()? == working_directory {
        return Err(invalid_input(
            "the bundle destination cannot be the project directory",
        ));
    }

    if std::fs::read_dir(&output)?.next().is_some() {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "the bundle destination must be empty",
        ));
    }

    Ok(output)
}

fn copy_tree(source: &Path, destination: &Path) -> io::Result<()> {
    let root_meta = std::fs::symlink_metadata(source)?;
    if root_meta.file_type().is_symlink() || !root_meta.file_type().is_dir() {
        return Err(invalid_input(format!(
            "app resource tree root cannot be a symbolic link: {}",
            source.display()
        )));
    }
    std::fs::create_dir(destination)?;
    for entry in std::fs::read_dir(source)? {
        let entry = entry?;
        let file_type = entry.file_type()?;
        let destination = destination.join(entry.file_name());
        if file_type.is_symlink() {
            return Err(invalid_input(format!(
                "app resources cannot contain symbolic links: {}",
                entry.path().display()
            )));
        }
        if file_type.is_dir() {
            copy_tree(&entry.path(), &destination)?;
        } else if file_type.is_file() {
            std::fs::copy(entry.path(), destination)?;
        }
    }
    Ok(())
}

// every file under the app folder as its path there, with forward slashes, in a stable order
fn app_files(app: &Path) -> io::Result<Vec<(String, PathBuf)>> {
    let root_meta = std::fs::symlink_metadata(app)?;
    if root_meta.file_type().is_symlink() || !root_meta.file_type().is_dir() {
        return Err(invalid_input(format!(
            "app bundle root cannot be a symbolic link: {}",
            app.display()
        )));
    }
    let mut files = Vec::new();
    let mut pending = vec![app.to_path_buf()];
    while let Some(directory) = pending.pop() {
        for entry in std::fs::read_dir(&directory)? {
            let entry = entry?;
            let file_type = entry.file_type()?;
            let path = entry.path();
            if file_type.is_symlink() {
                return Err(invalid_input(format!(
                    "app bundle cannot contain symbolic links: {}",
                    path.display()
                )));
            }
            if file_type.is_dir() {
                pending.push(path);
                continue;
            }
            if !file_type.is_file() {
                continue;
            }
            let relative = path
                .strip_prefix(app)
                .expect("the walk stays under the app folder")
                .components()
                .map(|component| component.as_os_str().to_string_lossy())
                .collect::<Vec<_>>()
                .join("/");
            files.push((relative, path));
        }
    }
    files.sort();
    Ok(files)
}

fn build(project: &Project, release: bool) -> Result<PathBuf, Box<dyn Error>> {
    let mut command = Command::new(cargo());
    command
        .args(["build", "--bin", &project.binary, "--manifest-path"])
        .arg(&project.manifest)
        .args(&project.cargo_features);
    if release {
        command.arg("--release");
    }
    if !command.status()?.success() {
        return Err(format!("cargo could not build the {} binary", project.binary).into());
    }

    let built = project
        .target_directory
        .join(if release { "release" } else { "debug" })
        .join(executable_name(&project.binary));
    if !built.is_file() {
        return Err(format!("cargo did not produce {}", built.display()).into());
    }
    Ok(built)
}

fn executable_name(name: &str) -> String {
    if cfg!(target_os = "windows") {
        format!("{name}.exe")
    } else {
        name.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn engine_parts_turn_into_cargo_features() {
        let engine = |parts: &[(&str, bool)]| -> BTreeMap<String, bool> {
            parts
                .iter()
                .map(|(part, kept)| (part.to_string(), *kept))
                .collect()
        };
        let lean = engine(&[("webgpu", false), ("media", false), ("webcodecs", false)]);
        let bare = engine(&[
            ("mimalloc", false),
            ("webgpu", false),
            ("media", false),
            ("webcodecs", false),
        ]);
        assert!(
            engine_features(None, "notes", Some(true))
                .expect("no engine entry changes nothing")
                .is_empty()
        );
        assert_eq!(
            engine_features(Some(&engine(&[("webgpu", false)])), "notes", Some(false)).unwrap(),
            ["--features", "ceri/mimalloc,ceri/media,ceri/webcodecs"]
        );
        assert!(
            engine_features(Some(&bare), "notes", Some(false))
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            engine_features(Some(&lean), "ceri", None).unwrap(),
            ["--no-default-features", "--features", "mimalloc"]
        );
        // defaults still on in the app's manifest, a part that needs another, an unknown part
        assert!(engine_features(Some(&lean), "notes", Some(true)).is_err());
        assert!(engine_features(Some(&lean), "notes", None).is_err());
        assert!(engine_features(Some(&engine(&[("media", false)])), "notes", Some(false)).is_err());
        assert!(engine_features(Some(&engine(&[("webgl", false)])), "notes", Some(false)).is_err());
    }

    #[test]
    fn defaults_to_a_release_bundle_of_the_current_project() {
        let Action::Bundle(options) = parse_args([]).unwrap() else {
            panic!("expected bundle options");
        };

        assert_eq!(
            options,
            Options {
                output: PathBuf::from("dist"),
                project: PathBuf::from("."),
                release: true,
                sign_key: None,
            }
        );
    }

    #[test]
    fn accepts_debug_project_and_output() {
        let Action::Bundle(options) = parse_args([
            OsString::from("--debug"),
            OsString::from("-p"),
            OsString::from("../clip"),
            OsString::from("--output"),
            OsString::from("artifacts/ceri"),
            OsString::from("--sign-key"),
            OsString::from("keys/release.ed25519"),
        ])
        .unwrap() else {
            panic!("expected bundle options");
        };

        assert_eq!(
            options,
            Options {
                output: PathBuf::from("artifacts/ceri"),
                project: PathBuf::from("../clip"),
                release: false,
                sign_key: Some(PathBuf::from("keys/release.ed25519")),
            }
        );
    }

    #[test]
    fn rejects_unknown_and_repeated_arguments() {
        let error = parse_args([OsString::from("--format")]).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        let error = parse_args(["-o", "a", "-o", "b"].map(OsString::from)).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
    }

    #[test]
    fn names_and_identifiers_stay_usable_as_paths() {
        assert!(check_identifier("lt.rot.clip").is_ok());
        assert!(check_identifier("lt/rot").is_err());
        assert!(check_name("Clip Recorder").is_ok());
        assert!(check_name("clip: beta").is_err());
        assert!(check_name("clip.").is_err());
    }

    #[test]
    fn refuses_to_replace_a_nonempty_bundle() {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let directory =
            env::temp_dir().join(format!("ceri-bundle-test-{}-{nonce}", std::process::id(),));
        std::fs::create_dir_all(&directory).unwrap();
        let marker = directory.join("keep.txt");
        std::fs::write(&marker, b"keep").unwrap();

        let error = prepare_output(&directory).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read(&marker).unwrap(), b"keep");

        std::fs::remove_file(marker).unwrap();
        std::fs::remove_dir(directory).unwrap();
    }

    #[test]
    fn rejects_reserved_names_traversal_and_bad_desktop_metadata() {
        for reserved in ["CON", "prn", "Aux.txt", "NUL.", "COM1", "lpt9.exe"] {
            assert!(is_windows_reserved_name(reserved), "{reserved}");
            assert!(check_name(reserved).is_err(), "{reserved}");
        }
        assert!(check_identifier("CON").is_err());
        assert!(check_identifier("com.app..evil").is_err());
        assert!(check_name(" leading").is_err());

        assert!(check_mime_type("text/plain").is_ok());
        assert!(check_mime_type("application/vnd.ceri+json").is_ok());
        assert!(check_mime_type("text/plain;charset=utf-8").is_err());
        assert!(check_mime_type("text/plain\nExec=evil").is_err());
        assert!(check_mime_type("noslash").is_err());

        assert!(check_category("Utility").is_ok());
        assert!(check_category("AudioVideo").is_ok());
        assert!(check_category("1Bad").is_err());
        assert!(check_category("Utility;Evil").is_err());

        let root = Path::new("proj");
        let mut ok_map = BTreeMap::new();
        ok_map.insert(
            PathBuf::from("assets/logo.png"),
            PathBuf::from("assets/logo.png"),
        );
        assert!(validate_resource_entries(root, "myapp", &ok_map).is_ok());

        let mut dup_case = BTreeMap::new();
        dup_case.insert(PathBuf::from("a"), PathBuf::from("assets/Data.json"));
        dup_case.insert(PathBuf::from("b"), PathBuf::from("assets/data.json"));
        assert!(validate_resource_entries(root, "myapp", &dup_case).is_err());

        let mut escape = BTreeMap::new();
        escape.insert(PathBuf::from("../secret"), PathBuf::from("secret"));
        assert!(validate_resource_entries(root, "myapp", &escape).is_err());

        let mut collision = BTreeMap::new();
        collision.insert(
            PathBuf::from("fake"),
            PathBuf::from(executable_name("myapp")),
        );
        assert!(validate_resource_entries(root, "myapp", &collision).is_err());

        let mut reserved_dest = BTreeMap::new();
        reserved_dest.insert(PathBuf::from("ok"), PathBuf::from("assets/CON.txt"));
        assert!(validate_resource_entries(root, "myapp", &reserved_dest).is_err());
    }

    #[test]
    fn verifies_bundle_manifest_sizes_and_rejects_missing_or_empty_executable() {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = env::temp_dir().join(format!("ceri-manifest-{}-{nonce}", std::process::id()));
        std::fs::create_dir_all(dir.join("assets")).unwrap();
        let exe = executable_name("demo");

        // missing main binary fails
        std::fs::write(dir.join("assets/readme.txt"), b"hello").unwrap();
        assert!(verify_bundle_manifest(&dir, &exe).is_err());

        // empty main binary fails
        std::fs::write(dir.join(&exe), b"").unwrap();
        assert!(verify_bundle_manifest(&dir, &exe).is_err());

        // valid executable + asset produces exact byte summary
        std::fs::write(dir.join(&exe), b"ELF_OR_PE_PAYLOAD").unwrap();
        let summary = verify_bundle_manifest(&dir, &exe).expect("valid bundle manifest");
        assert_eq!(summary.file_count, 2);
        assert_eq!(summary.executable_bytes, 17);
        assert_eq!(summary.total_bytes, 22);

        // file-count and total-byte caps fail cleanly
        assert!(verify_bundle_manifest_with_limits(&dir, &exe, 1, 1024).is_err());
        assert!(verify_bundle_manifest_with_limits(&dir, &exe, 10, 21).is_err());
        assert!(verify_bundle_manifest_with_limits(&dir, &exe, 2, 22).is_ok());

        // bounded regular file reader rejects directories and oversized files
        assert!(read_regular_file_bounded(&dir.join("assets"), 1024, "asset").is_err());
        assert!(read_regular_file_bounded(&dir.join(&exe), 8, "exe").is_err());
        assert_eq!(
            read_regular_file_bounded(&dir.join(&exe), 17, "exe")
                .unwrap()
                .len(),
            17
        );

        #[cfg(unix)]
        {
            let link_file = dir.join("assets/escape.txt");
            std::os::unix::fs::symlink(dir.join(&exe), &link_file).unwrap();
            assert!(app_files(&dir).is_err());
            assert!(verify_bundle_manifest(&dir, &exe).is_err());
            assert!(read_regular_file_bounded(&link_file, 1024, "link").is_err());
            let dst = dir.join("copy_out");
            assert!(copy_tree(&dir.join("assets"), &dst).is_err());
            let _ = std::fs::remove_file(&link_file);

            let link_root = dir.parent().unwrap().join(format!(
                "ceri-manifest-rootlink-{}-{nonce}",
                std::process::id()
            ));
            std::os::unix::fs::symlink(&dir, &link_root).unwrap();
            assert!(app_files(&link_root).is_err());
            let _ = std::fs::remove_file(&link_root);
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ed25519_signed_manifest_verifies_offline_and_rejects_tampered_payloads() {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = env::temp_dir().join(format!("ceri-sign-main-{}-{nonce}", std::process::id()));
        let app = root.join("app");
        std::fs::create_dir_all(app.join("assets")).unwrap();
        let exe = executable_name("signed_demo");
        std::fs::write(app.join(&exe), b"BINARY_PAYLOAD_V1").unwrap();
        std::fs::write(app.join("assets/config.json"), b"{\"mode\":\"ok\"}").unwrap();

        let seed_hex = "9d61b19deffd5a60ba844af492ec2cc44449c5697b326919703bac031cae7f60";
        let key_hex_path = root.join("release.key");
        std::fs::write(&key_hex_path, format!("{seed_hex}\n")).unwrap();
        let seed = sign::load_signing_seed(&key_hex_path).expect("hex key loads");
        let raw_key_path = root.join("release.raw");
        std::fs::write(&raw_key_path, seed).unwrap();
        assert_eq!(sign::load_signing_seed(&raw_key_path).unwrap(), seed);
        let pub_key = sign::ed25519_public_key(&seed);

        let env_sig = sign::sign_app_manifest(&app, "dev.ceri.signed", "1.0.0", &exe, &seed)
            .expect("manifest signs");
        assert_eq!(env_sig.algorithm, "ed25519");

        // valid offline verification succeeds
        let verified = sign::verify_manifest_signature(&app, &pub_key).expect("verify ok");
        assert_eq!(verified.manifest.identifier, "dev.ceri.signed");
        assert_eq!(verified.manifest.files.len(), 2);

        // wrong trusted public key fails
        let wrong_pk = sign::ed25519_public_key(&[0x55u8; 32]);
        assert!(sign::verify_manifest_signature(&app, &wrong_pk).is_err());

        // extra unsigned file fails
        std::fs::write(app.join("assets/rogue.bin"), b"evil").unwrap();
        assert!(sign::verify_manifest_signature(&app, &pub_key).is_err());
        std::fs::remove_file(app.join("assets/rogue.bin")).unwrap();

        // tampered executable payload fails
        std::fs::write(app.join(&exe), b"BINARY_PAYLOAD_V2").unwrap();
        assert!(sign::verify_manifest_signature(&app, &pub_key).is_err());
        std::fs::write(app.join(&exe), b"BINARY_PAYLOAD_V1").unwrap();
        assert!(sign::verify_manifest_signature(&app, &pub_key).is_ok());

        // tampered manifest json fails signature verification
        let manifest_path = app.join(sign::MANIFEST_FILENAME);
        let orig = std::fs::read(&manifest_path).unwrap();
        let tampered = String::from_utf8(orig.clone())
            .unwrap()
            .replace("1.0.0", "1.0.1");
        std::fs::write(&manifest_path, tampered).unwrap();
        assert!(sign::verify_manifest_signature(&app, &pub_key).is_err());
        std::fs::write(&manifest_path, orig).unwrap();

        // tampered sbom json fails verification and missing sbom fails when bound in envelope
        let sbom_path = app.join(sign::SBOM_FILENAME);
        let orig_sbom = std::fs::read(&sbom_path).expect("sbom written");
        let bad_sbom = String::from_utf8(orig_sbom.clone())
            .unwrap()
            .replace("1.0.0", "2.0.0");
        std::fs::write(&sbom_path, bad_sbom).unwrap();
        assert!(sign::verify_manifest_signature(&app, &pub_key).is_err());
        std::fs::remove_file(&sbom_path).unwrap();
        assert!(sign::verify_manifest_signature(&app, &pub_key).is_err());
        std::fs::write(&sbom_path, orig_sbom).unwrap();
        let verified_sbom = sign::verify_manifest_signature(&app, &pub_key).expect("restored sbom");
        assert!(verified_sbom.sbom_verified);

        // resource colliding with signature metadata is rejected
        let mut collide = BTreeMap::new();
        collide.insert(
            PathBuf::from("m.json"),
            PathBuf::from(sign::MANIFEST_FILENAME),
        );
        assert!(validate_resource_entries(Path::new("proj"), "demo", &collide).is_err());
        let mut collide_sbom = BTreeMap::new();
        collide_sbom.insert(PathBuf::from("s.json"), PathBuf::from(sign::SBOM_FILENAME));
        assert!(validate_resource_entries(Path::new("proj"), "demo", &collide_sbom).is_err());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn cli_parses_verify_flags_and_rejects_conflicting_combinations() {
        assert_eq!(
            parse_args(["--verify", "dist/demo.deb"].map(OsString::from)).unwrap(),
            Action::Verify(VerifyOptions {
                artifact: PathBuf::from("dist/demo.deb"),
                public_key: None,
                sig: None,
            })
        );
        assert_eq!(
            parse_args(
                [
                    "--verify",
                    "dist/demo-setup.exe",
                    "--public-key",
                    "keys/release.pub",
                    "--sig",
                    "dist/custom.sig",
                ]
                .map(OsString::from)
            )
            .unwrap(),
            Action::Verify(VerifyOptions {
                artifact: PathBuf::from("dist/demo-setup.exe"),
                public_key: Some(PathBuf::from("keys/release.pub")),
                sig: Some(PathBuf::from("dist/custom.sig")),
            })
        );
        assert!(parse_args(["--verify", "a.deb", "--debug"].map(OsString::from)).is_err());
        assert!(parse_args(["--verify", "a.deb", "-o", "out"].map(OsString::from)).is_err());
        assert!(parse_args(["--public-key", "k.pub"].map(OsString::from)).is_err());
        assert!(parse_args(["--sig", "a.sig"].map(OsString::from)).is_err());
    }
}
