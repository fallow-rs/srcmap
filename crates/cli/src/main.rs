#![allow(
    clippy::print_stdout,
    clippy::print_stderr,
    reason = "CLI commands intentionally write user-facing output"
)]

use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, Instant};

use cap_fs_ext::{DirExt, FollowSymlinks, OpenOptionsFollowExt};
use cap_std::ambient_authority;
use cap_std::fs::{Dir, OpenOptions};
use clap::{Parser, Subcommand};
use srcmap_codec::{decode, encode};
use srcmap_remapping::{ConcatBuilder, remap};
use srcmap_sourcemap::utils::resolve_source_map_url;
use srcmap_sourcemap::{
    Bias, Mapping, OriginalLocation, SourceMap, SourceMappingUrl, extract_css_debug_id,
    extract_debug_id, parse_source_mapping_url,
};
use url::Url;

const FETCH_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_FETCH_REDIRECTS: usize = 10;

#[derive(Parser)]
#[command(
    name = "srcmap",
    about = "Inspect, validate, compose, and manipulate source maps",
    version
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Show source map metadata and statistics
    Info {
        /// Source map file (use `-` for stdin)
        file: PathBuf,

        /// Output as JSON
        #[arg(long)]
        json: bool,
    },

    /// Validate a source map file
    Validate {
        /// Source map file (use `-` for stdin)
        file: PathBuf,

        /// Generated file. Compares its `debugId` comment with the `debugId` of the source map
        #[arg(long, value_name = "PATH")]
        generated: Option<PathBuf>,

        /// Output as JSON
        #[arg(long)]
        json: bool,
    },

    /// Look up the original position for a generated position
    Lookup {
        /// Source map file
        file: PathBuf,

        /// Generated line (0-based)
        line: u32,

        /// Generated column (0-based)
        column: u32,

        /// Search bias: "glb" (default, greatest lower bound) or "lub" (least upper bound)
        #[arg(long, default_value = "glb")]
        bias: String,

        /// Number of context lines to show around the matched position
        #[arg(long, default_value = "0")]
        context: u32,

        /// Output as JSON
        #[arg(long)]
        json: bool,
    },

    /// Reverse lookup: find the generated position for an original position
    Resolve {
        /// Source map file
        file: PathBuf,

        /// Source filename to look up
        #[arg(long)]
        source: String,

        /// Original line (0-based)
        line: u32,

        /// Original column (0-based)
        column: u32,

        /// Search bias: "lub" (default, least upper bound) or "glb" (greatest lower bound)
        #[arg(long, default_value = "lub")]
        bias: String,

        /// Output as JSON
        #[arg(long)]
        json: bool,
    },

    /// Decode a VLQ mappings string to JSON
    Decode {
        /// VLQ-encoded mappings string (omit to read from stdin)
        mappings: Option<String>,

        /// Output as compact single-line JSON
        #[arg(long)]
        compact: bool,
    },

    /// Encode decoded mappings JSON back to a VLQ string
    Encode {
        /// JSON file with decoded mappings (omit to read from stdin)
        file: Option<PathBuf>,

        /// Output as JSON (wraps result in {"vlq": "..."})
        #[arg(long)]
        json: bool,
    },

    /// List all mappings in a source map
    Mappings {
        /// Source map file
        file: PathBuf,

        /// Filter by source filename
        #[arg(long)]
        source: Option<String>,

        /// Maximum number of mappings to show
        #[arg(long, default_value = "50")]
        limit: usize,

        /// Skip first N mappings
        #[arg(long, default_value = "0")]
        offset: usize,

        /// Output as JSON
        #[arg(long)]
        json: bool,
    },

    /// Concatenate multiple source maps into one
    Concat {
        /// Source map files to concatenate (in order)
        files: Vec<PathBuf>,

        /// Output file (stdout if omitted)
        #[arg(short, long)]
        output: Option<PathBuf>,

        /// Output filename to embed in the map
        #[arg(long)]
        file_name: Option<String>,

        /// Output as JSON with metadata (instead of raw source map)
        #[arg(long)]
        json: bool,

        /// Validate without writing output
        #[arg(long)]
        dry_run: bool,
    },

    /// Compose/remap source maps through a transform chain
    Remap {
        /// Outer (final transform) source map
        file: PathBuf,

        /// Directory to search for upstream source maps
        #[arg(long)]
        dir: Option<PathBuf>,

        /// Explicit upstream source map files (source=path pairs)
        #[arg(long = "upstream", value_name = "SOURCE=PATH")]
        upstreams: Vec<String>,

        /// Output file (stdout if omitted)
        #[arg(short, long)]
        output: Option<PathBuf>,

        /// Output as JSON with metadata (instead of raw source map)
        #[arg(long)]
        json: bool,

        /// Validate without writing output
        #[arg(long)]
        dry_run: bool,
    },

    /// Symbolicate a stack trace using source maps
    Symbolicate {
        /// File containing the stack trace (use `-` for stdin)
        file: PathBuf,

        /// Directory to search for source maps
        #[arg(long)]
        dir: Option<PathBuf>,

        /// Explicit source map files (source=path pairs)
        #[arg(long = "map", value_name = "SOURCE=PATH")]
        maps: Vec<String>,

        /// Output as JSON
        #[arg(long)]
        json: bool,
    },

    /// Inspect ECMA-426 scopes and variable bindings in a source map
    Scopes {
        /// Source map file
        file: PathBuf,

        /// Output as JSON
        #[arg(long)]
        json: bool,
    },

    /// Fetch a JavaScript/CSS bundle and its source map from a URL
    Fetch {
        /// URL of the JavaScript or CSS file
        url: String,

        /// Output directory (default: current directory)
        #[arg(short, long)]
        output: Option<PathBuf>,

        /// Allow redirects and source maps on a different origin
        #[arg(long)]
        allow_cross_origin: bool,

        /// Output as JSON
        #[arg(long)]
        json: bool,
    },

    /// List or extract original sources embedded in a source map
    Sources {
        /// Source map file
        file: PathBuf,

        /// Extract sourcesContent to files on disk
        #[arg(long)]
        extract: bool,

        /// Output directory for extracted files (default: current directory)
        #[arg(short, long)]
        output: Option<PathBuf>,

        /// Output as JSON
        #[arg(long)]
        json: bool,
    },

    /// Describe all commands and their arguments as JSON (for agent introspection)
    Schema,
}

struct CliError {
    message: String,
    code: &'static str,
}

impl CliError {
    fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self { message: message.into(), code }
    }

    fn io(message: impl Into<String>) -> Self {
        Self::new("IO_ERROR", message)
    }

    fn parse(message: impl Into<String>) -> Self {
        Self::new("PARSE_ERROR", message)
    }

    fn not_found(message: impl Into<String>) -> Self {
        Self::new("NOT_FOUND", message)
    }

    fn validation(message: impl Into<String>) -> Self {
        Self::new("VALIDATION_ERROR", message)
    }

    fn path_traversal(message: impl Into<String>) -> Self {
        Self::new("PATH_TRAVERSAL", message)
    }

    fn invalid_input(message: impl Into<String>) -> Self {
        Self::new("INVALID_INPUT", message)
    }

    fn fetch_error(message: impl Into<String>) -> Self {
        Self::new("FETCH_ERROR", message)
    }

    fn to_json(&self) -> String {
        serde_json::to_string_pretty(&serde_json::json!({
            "error": self.message,
            "code": self.code,
        }))
        .unwrap()
    }
}

enum HttpGetError {
    NotFound(CliError),
    Failure(CliError),
}

impl From<CliError> for HttpGetError {
    fn from(error: CliError) -> Self {
        Self::Failure(error)
    }
}

impl From<HttpGetError> for CliError {
    fn from(error: HttpGetError) -> Self {
        match error {
            HttpGetError::NotFound(error) | HttpGetError::Failure(error) => error,
        }
    }
}

/// Reject strings containing ASCII control characters (below 0x20, except newline/tab)
fn reject_control_chars(input: &str, label: &str) -> Result<(), CliError> {
    for (i, byte) in input.bytes().enumerate() {
        if byte < 0x20 && byte != b'\n' && byte != b'\r' && byte != b'\t' {
            return Err(CliError::invalid_input(format!(
                "{label} contains control character 0x{byte:02x} at offset {i}"
            )));
        }
    }
    Ok(())
}

/// Validate that a path does not escape the sandbox directory via traversal
fn validate_safe_path(path: &Path, sandbox: &Path) -> Result<PathBuf, CliError> {
    let canonical = path
        .canonicalize()
        .map_err(|e| CliError::io(format!("failed to resolve path {}: {e}", path.display())))?;
    let sandbox_canonical = sandbox.canonicalize().map_err(|e| {
        CliError::io(format!("failed to resolve sandbox {}: {e}", sandbox.display()))
    })?;
    if !canonical.starts_with(&sandbox_canonical) {
        return Err(CliError::path_traversal(format!(
            "path {} escapes sandbox directory {}",
            path.display(),
            sandbox.display()
        )));
    }
    Ok(canonical)
}

/// Validate an output path: must be within CWD
fn validate_output_path(path: &Path) -> Result<(), CliError> {
    let cwd = std::env::current_dir().map_err(|e| CliError::io(format!("cannot get cwd: {e}")))?;

    // For output files that don't exist yet, validate the parent directory
    if let Some(parent) = path.parent() {
        if parent.as_os_str().is_empty() {
            // Relative path with no parent dir component — within CWD
            return Ok(());
        }
        let parent_canonical = parent.canonicalize().map_err(|e| {
            CliError::io(format!(
                "output parent directory {} does not exist: {e}",
                parent.display()
            ))
        })?;
        let cwd_canonical =
            cwd.canonicalize().map_err(|e| CliError::io(format!("failed to resolve cwd: {e}")))?;
        if !parent_canonical.starts_with(&cwd_canonical) {
            return Err(CliError::path_traversal(format!(
                "output path {} escapes current working directory",
                path.display()
            )));
        }
    }
    Ok(())
}

/// Validate a source name from a source map (used in remap directory search)
fn validate_source_name(source: &str) -> Result<(), CliError> {
    reject_control_chars(source, "source name")?;
    if source.contains("..") {
        return Err(CliError::path_traversal(format!(
            "source name contains path traversal: {source}"
        )));
    }
    if source.contains('?') || source.contains('#') {
        return Err(CliError::invalid_input(format!(
            "source name contains invalid characters (? or #): {source}"
        )));
    }
    if source.contains('%') {
        return Err(CliError::invalid_input(format!(
            "source name contains percent-encoding: {source}"
        )));
    }
    Ok(())
}

fn read_file_or_stdin(path: &Path) -> Result<String, CliError> {
    if path.as_os_str() == "-" {
        let mut buf = String::new();
        io::stdin()
            .read_to_string(&mut buf)
            .map_err(|e| CliError::io(format!("failed to read stdin: {e}")))?;
        Ok(buf)
    } else {
        fs::read_to_string(path)
            .map_err(|e| CliError::io(format!("failed to read {}: {e}", path.display())))
    }
}

fn parse_source_map(path: &Path) -> Result<(SourceMap, String), CliError> {
    let json = read_file_or_stdin(path)?;
    let sm = SourceMap::from_json(&json)
        .map_err(|e| CliError::parse(format!("invalid source map: {e}")))?;
    Ok((sm, json))
}

fn write_output(output: &Option<PathBuf>, content: &str) -> Result<(), CliError> {
    match output {
        Some(path) => {
            validate_output_path(path)?;
            fs::write(path, content)
                .map_err(|e| CliError::io(format!("failed to write {}: {e}", path.display())))
        }
        None => {
            println!("{content}");
            Ok(())
        }
    }
}

fn output_dir_or_cwd(output: &Option<PathBuf>) -> Result<PathBuf, CliError> {
    match output {
        Some(dir) => Ok(dir.clone()),
        None => std::env::current_dir().map_err(|e| CliError::io(format!("cannot get cwd: {e}"))),
    }
}

fn fetch_timeout() -> Duration {
    #[cfg(debug_assertions)]
    if let Some(milliseconds) = std::env::var("SRCMAP_FETCH_TIMEOUT_MS")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .filter(|value| *value > 0)
    {
        return Duration::from_millis(milliseconds);
    }

    FETCH_TIMEOUT
}

fn http_agent() -> ureq::Agent {
    let tls_config = ureq::tls::TlsConfig::builder()
        .unversioned_rustls_crypto_provider(std::sync::Arc::new(
            rustls::crypto::aws_lc_rs::default_provider(),
        ))
        .build();
    let config = ureq::Agent::config_builder()
        .tls_config(tls_config)
        .timeout_global(Some(fetch_timeout()))
        .max_redirects(0)
        .build();
    ureq::Agent::new_with_config(config)
}

fn same_origin(left: &Url, right: &Url) -> bool {
    left.scheme() == right.scheme()
        && left.host_str() == right.host_str()
        && left.port_or_known_default() == right.port_or_known_default()
}

fn ensure_same_origin(
    initial: &Url,
    candidate: &Url,
    allow_cross_origin: bool,
) -> Result<(), CliError> {
    if allow_cross_origin || same_origin(initial, candidate) {
        return Ok(());
    }

    Err(CliError::fetch_error(format!(
        "cross-origin fetch from {initial} to {candidate} requires --allow-cross-origin"
    )))
}

fn fetch_request_error(url: &Url, error: ureq::Error) -> CliError {
    if matches!(error, ureq::Error::Timeout(_)) {
        CliError::fetch_error(format!("fetch timed out for {url}"))
    } else {
        CliError::fetch_error(format!("failed to fetch {url}: {error}"))
    }
}

fn http_get(
    agent: &ureq::Agent,
    initial_url: &Url,
    allow_cross_origin: bool,
) -> Result<(Url, String), HttpGetError> {
    let mut current_url = initial_url.clone();
    let deadline = Instant::now() + fetch_timeout();

    for redirect_count in 0..=MAX_FETCH_REDIRECTS {
        let remaining = deadline
            .checked_duration_since(Instant::now())
            .ok_or_else(|| CliError::fetch_error(format!("fetch timed out for {current_url}")))?;
        let mut response = agent
            .get(current_url.as_str())
            .header("User-Agent", concat!("srcmap-cli/", env!("CARGO_PKG_VERSION")))
            .config()
            .http_status_as_error(false)
            .timeout_global(Some(remaining))
            .build()
            .call()
            .map_err(|error| fetch_request_error(&current_url, error))?;
        let status = response.status().as_u16();

        if matches!(status, 301 | 302 | 303 | 307 | 308) {
            if redirect_count == MAX_FETCH_REDIRECTS {
                return Err(CliError::fetch_error(format!(
                    "too many redirects while fetching {initial_url}"
                ))
                .into());
            }
            let location = response
                .headers()
                .get("Location")
                .and_then(|value| value.to_str().ok())
                .ok_or_else(|| {
                    CliError::fetch_error(format!("redirect from {current_url} has no Location"))
                })?;
            let next_url = current_url.join(location).map_err(|error| {
                CliError::fetch_error(format!(
                    "invalid redirect URL {location:?} from {current_url}: {error}"
                ))
            })?;
            validate_http_url(&next_url)?;
            ensure_same_origin(initial_url, &next_url, allow_cross_origin)?;
            current_url = next_url;
            continue;
        }

        if status == 404 {
            return Err(HttpGetError::NotFound(CliError::fetch_error(format!(
                "HTTP 404 for {current_url}"
            ))));
        }

        if status != 200 {
            return Err(CliError::fetch_error(format!("HTTP {status} for {current_url}")).into());
        }

        let body = response
            .body_mut()
            .read_to_string()
            .map_err(|error| fetch_request_error(&current_url, error))?;
        return Ok((current_url, body));
    }

    unreachable!("bounded redirect loop always returns")
}

fn validate_url_filename(name: &str) -> Result<(), CliError> {
    if matches!(name, "." | "..") || name.contains('/') || name.contains('\\') || name.contains(':')
    {
        return Err(CliError::fetch_error(format!("unsafe filename in fetched URL: {name:?}")));
    }
    Ok(())
}

fn url_filename(url: &Url) -> Result<String, CliError> {
    let name = url
        .path_segments()
        .and_then(|mut segments| segments.next_back())
        .filter(|segment| !segment.is_empty())
        .unwrap_or("bundle.js");
    validate_url_filename(name)?;
    Ok(name.to_string())
}

fn sanitize_source_path(source: &str) -> Result<PathBuf, CliError> {
    if source.contains('\\') {
        return Err(CliError::path_traversal("source name contains a backslash"));
    }

    let stripped = source
        .strip_prefix("webpack:///")
        .or_else(|| source.strip_prefix("webpack://"))
        .or_else(|| source.strip_prefix("file:///"))
        .or_else(|| source.strip_prefix("file://"))
        .unwrap_or(source);

    if stripped.is_empty() {
        return Err(CliError::invalid_input("empty source name after stripping prefixes"));
    }
    let bytes = stripped.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return Err(CliError::path_traversal(format!(
            "source name contains a drive prefix: {source}"
        )));
    }

    let mut components = Vec::new();
    for component in Path::new(stripped).components() {
        match component {
            Component::Prefix(_) | Component::RootDir => {
                return Err(CliError::path_traversal(format!("source name is absolute: {source}")));
            }
            Component::ParentDir => {
                components.pop();
            }
            Component::CurDir => {}
            Component::Normal(value) => {
                components.push(value.to_os_string());
            }
        }
    }

    if components.is_empty() {
        return Err(CliError::invalid_input(format!(
            "source name resolves to empty path: {source}"
        )));
    }

    let path: PathBuf = components.into_iter().collect();
    if !path.is_relative() {
        return Err(CliError::path_traversal(format!("source name is not relative: {source}")));
    }
    Ok(path)
}

struct ExtractionTarget {
    parent: Dir,
    file_name: OsString,
    display_path: PathBuf,
}

fn extraction_io(action: &str, path: &Path, error: &io::Error) -> CliError {
    CliError::io(format!("{action} {}: {error}", path.display()))
}

fn is_known_immutable_root_alias(name: &OsStr) -> bool {
    #[cfg(target_os = "macos")]
    {
        name == OsStr::new("var") || name == OsStr::new("tmp")
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = name;
        false
    }
}

fn open_or_create_output_component(
    parent: &Dir,
    name: &OsStr,
    output_dir: &Path,
    allow_root_alias: bool,
) -> Result<Dir, CliError> {
    match parent.open_dir_nofollow(name) {
        Ok(directory) => return Ok(directory),
        Err(error) if error.kind() != io::ErrorKind::NotFound => {
            if allow_root_alias
                && is_known_immutable_root_alias(name)
                && parent
                    .symlink_metadata(name)
                    .is_ok_and(|metadata| metadata.file_type().is_symlink())
            {
                // These macOS root aliases are not mutable by ordinary users.
                return parent.open_dir(name).map_err(|open_error| {
                    extraction_io("failed to open output directory", output_dir, &open_error)
                });
            }
            return Err(extraction_io("failed to open output directory", output_dir, &error));
        }
        Err(_) => {}
    }

    match parent.create_dir(name) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => {
            return Err(extraction_io("failed to create output directory", output_dir, &error));
        }
    }

    parent
        .open_dir_nofollow(name)
        .map_err(|error| extraction_io("failed to open output directory", output_dir, &error))
}

fn open_or_create_output_dir(output_dir: &Path) -> Result<Dir, CliError> {
    let absolute = std::path::absolute(output_dir)
        .map_err(|error| extraction_io("failed to resolve output directory", output_dir, &error))?;
    let root_path = absolute.ancestors().last().ok_or_else(|| {
        CliError::io(format!("output directory has no root: {}", output_dir.display()))
    })?;
    let relative = absolute.strip_prefix(root_path).map_err(|error| {
        CliError::io(format!(
            "failed to resolve output directory {}: {error}",
            output_dir.display()
        ))
    })?;
    let mut components = Vec::new();
    for component in relative.components() {
        match component {
            Component::Normal(name) => components.push(name.to_os_string()),
            Component::CurDir => {}
            Component::ParentDir => {
                components.pop().ok_or_else(|| {
                    CliError::path_traversal(format!(
                        "output directory escapes its filesystem root: {}",
                        output_dir.display()
                    ))
                })?;
            }
            Component::Prefix(_) | Component::RootDir => {
                return Err(CliError::invalid_input(format!(
                    "output directory contains an unexpected root component: {}",
                    output_dir.display()
                )));
            }
        }
    }

    let mut current = Dir::open_ambient_dir(root_path, ambient_authority())
        .map_err(|error| extraction_io("failed to open output directory", output_dir, &error))?;
    for (index, component) in components.iter().enumerate() {
        current = open_or_create_output_component(&current, component, output_dir, index == 0)?;
    }
    Ok(current)
}

fn parent_entry_is_unsafe(parent: &Dir, name: &OsStr) -> Result<bool, CliError> {
    match parent.symlink_metadata(name) {
        Ok(metadata) => Ok(metadata.file_type().is_symlink() || !metadata.is_dir()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(CliError::io(format!(
            "failed to inspect extraction parent {}: {error}",
            name.to_string_lossy()
        ))),
    }
}

fn open_or_create_extraction_parent(parent: &Dir, name: &OsStr) -> Result<Option<Dir>, CliError> {
    match parent.open_dir_nofollow(name) {
        Ok(directory) => return Ok(Some(directory)),
        Err(error) if error.kind() != io::ErrorKind::NotFound => {
            return if parent_entry_is_unsafe(parent, name)? {
                Ok(None)
            } else {
                Err(CliError::io(format!(
                    "failed to open extraction parent {}: {error}",
                    name.to_string_lossy()
                )))
            };
        }
        Err(_) => {}
    }

    match parent.create_dir(name) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => {
            return Err(CliError::io(format!(
                "failed to create extraction parent {}: {error}",
                name.to_string_lossy()
            )));
        }
    }

    match parent.open_dir_nofollow(name) {
        Ok(directory) => Ok(Some(directory)),
        Err(error) => {
            if parent_entry_is_unsafe(parent, name)? {
                Ok(None)
            } else {
                Err(CliError::io(format!(
                    "failed to open extraction parent {}: {error}",
                    name.to_string_lossy()
                )))
            }
        }
    }
}

fn prepare_extraction_target(
    root: &Dir,
    output_dir: &Path,
    relative: &Path,
) -> Result<Option<ExtractionTarget>, CliError> {
    if !relative.is_relative() {
        return Ok(None);
    }

    let Some(file_name) = relative.file_name() else {
        return Ok(None);
    };
    let mut current = root.try_clone().map_err(|error| {
        extraction_io("failed to clone output directory handle for", output_dir, &error)
    })?;
    for component in relative.parent().into_iter().flat_map(Path::components) {
        let Component::Normal(value) = component else {
            return Ok(None);
        };
        let Some(next) = open_or_create_extraction_parent(&current, value)? else {
            return Ok(None);
        };
        current = next;
    }

    Ok(Some(ExtractionTarget {
        parent: current,
        file_name: file_name.to_os_string(),
        display_path: output_dir.join(relative),
    }))
}

fn create_extraction_file(
    target: ExtractionTarget,
) -> Result<Option<(cap_std::fs::File, ExtractionTarget)>, CliError> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true).follow(FollowSymlinks::No);
    match target.parent.open_with(&target.file_name, &options) {
        Ok(file) => Ok(Some((file, target))),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Ok(None),
        Err(error) => match target.parent.symlink_metadata(&target.file_name) {
            Ok(_) => Ok(None),
            Err(metadata_error) if metadata_error.kind() == io::ErrorKind::NotFound => {
                Err(extraction_io("failed to create", &target.display_path, &error))
            }
            Err(metadata_error) => {
                Err(extraction_io("failed to inspect", &target.display_path, &metadata_error))
            }
        },
    }
}

fn format_size(bytes: usize) -> String {
    if bytes < 1024 {
        format!("{bytes} B")
    } else if bytes < 1024 * 1024 {
        format!("{:.1} KB", bytes as f64 / 1024.0)
    } else {
        format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
    }
}

fn print_info_json(sm: &SourceMap, raw_len: usize) {
    let has_content = sm.sources_content.iter().filter(|c| c.is_some()).count();
    let content_size: usize =
        sm.sources_content.iter().filter_map(|c| c.as_ref()).map(|s| s.len()).sum();

    let obj = serde_json::json!({
        "file": sm.file,
        "sourceRoot": sm.source_root,
        "sources": sm.sources.len(),
        "names": sm.names.len(),
        "mappings": sm.mapping_count(),
        "rangeMappings": sm.range_mapping_count(),
        "lines": sm.line_count(),
        "sourcesWithContent": has_content,
        "totalContentSize": content_size,
        "fileSize": raw_len,
        "ignoreList": sm.ignore_list,
        "debugId": sm.debug_id,
    });
    println!("{}", serde_json::to_string_pretty(&obj).unwrap());
}

fn print_info_summary(sm: &SourceMap, raw_len: usize) {
    if let Some(ref f) = sm.file {
        println!("File:         {f}");
    }
    if let Some(ref root) = sm.source_root {
        println!("Source root:   {root}");
    }
    println!("Sources:      {}", sm.sources.len());
    println!("Names:        {}", sm.names.len());
    println!("Mappings:     {}", sm.mapping_count());
    if sm.has_range_mappings() {
        println!("  Range:      {} range mappings", sm.range_mapping_count());
    }
    println!("Lines:        {}", sm.line_count());
    println!("File size:    {}", format_size(raw_len));

    let has_content = sm.sources_content.iter().filter(|c| c.is_some()).count();
    if has_content > 0 {
        let content_size: usize =
            sm.sources_content.iter().filter_map(|c| c.as_ref()).map(|s| s.len()).sum();
        println!(
            "Content:      {has_content}/{} sources ({})",
            sm.sources.len(),
            format_size(content_size)
        );
    }

    if let Some(ref id) = sm.debug_id {
        println!("Debug ID:     {id}");
    }

    if !sm.ignore_list.is_empty() {
        println!("Ignore list:  {} sources", sm.ignore_list.len());
    }
}

fn print_info_sources(sm: &SourceMap) {
    println!();
    println!("Sources:");
    for (i, s) in sm.sources.iter().enumerate() {
        let ignored = if sm.ignore_list.contains(&(i as u32)) { " (ignored)" } else { "" };
        let content = match sm.sources_content.get(i) {
            Some(Some(c)) => format!(" [{}]", format_size(c.len())),
            _ => String::new(),
        };
        println!("  {i}: {s}{content}{ignored}");
    }
}

fn print_info_names(sm: &SourceMap) {
    if sm.names.is_empty() {
        return;
    }

    println!();
    println!("Names ({}):", sm.names.len());
    let display_count = sm.names.len().min(20);
    for name in &sm.names[..display_count] {
        println!("  {name}");
    }
    if sm.names.len() > 20 {
        println!("  ... and {} more", sm.names.len() - 20);
    }
}

fn cmd_info(file: &Path, json: bool) -> Result<(), CliError> {
    let (sm, raw) = parse_source_map(file)?;

    if json {
        print_info_json(&sm, raw.len());
    } else {
        print_info_summary(&sm, raw.len());
        print_info_sources(&sm);
        print_info_names(&sm);
    }

    Ok(())
}

/// The result of a comparison between the debug ID of a generated file and
/// the debug ID of its source map.
struct DebugIdCheck {
    map: Option<String>,
    generated: Option<String>,
}

impl DebugIdCheck {
    /// Reads the generated file and compares its debug ID with the debug ID of `sm`.
    ///
    /// A file with the extension `.css` has the CSS comment form. The comment
    /// is ASCII, so bytes that are not UTF-8 in the file do not prevent the read.
    fn new(sm: &SourceMap, generated: &Path) -> Result<Self, CliError> {
        let bytes = fs::read(generated)
            .map_err(|e| CliError::io(format!("failed to read {}: {e}", generated.display())))?;
        let source = String::from_utf8_lossy(&bytes);
        let is_css = generated.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("css"));
        let extract = if is_css { extract_css_debug_id } else { extract_debug_id };
        Ok(Self {
            map: sm.debug_id.as_deref().map(str::to_ascii_lowercase),
            generated: extract(&source),
        })
    }

    /// The `status` value of the JSON output.
    fn status(&self) -> &'static str {
        match (&self.map, &self.generated) {
            (Some(map), Some(generated)) if map == generated => "match",
            (Some(_), Some(_)) => "mismatch",
            (Some(_), None) => "missing-in-generated",
            (None, Some(_)) => "missing-in-map",
            (None, None) => "absent",
        }
    }

    /// A debug ID is optional. The check fails only when one side has an ID
    /// that the other side does not have.
    fn passed(&self) -> bool {
        matches!(self.status(), "match" | "absent")
    }

    fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "status": self.status(),
            "map": self.map,
            "generated": self.generated,
        })
    }

    fn print(&self) {
        match (&self.map, &self.generated) {
            (Some(_), Some(generated)) if self.passed() => {
                println!("  Debug ID: match ({generated})");
            }
            (Some(map), Some(generated)) => eprintln!(
                "Debug ID mismatch: the generated file has {generated}, the source map has {map}"
            ),
            (Some(map), None) => eprintln!(
                "Debug ID missing: the generated file has no debug ID, the source map has {map}"
            ),
            (None, Some(generated)) => eprintln!(
                "Debug ID missing: the generated file has {generated}, the source map has no debug ID"
            ),
            (None, None) => println!("  Debug ID: none in the generated file and the source map"),
        }
    }
}

fn cmd_validate(file: &Path, generated: Option<&Path>, json: bool) -> Result<bool, CliError> {
    let raw = read_file_or_stdin(file)?;
    match SourceMap::from_json(&raw) {
        Ok(sm) => {
            let debug_id = generated.map(|path| DebugIdCheck::new(&sm, path)).transpose()?;
            if json {
                let mut obj = serde_json::json!({
                    "valid": true,
                    "version": 3,
                    "sources": sm.sources.len(),
                    "names": sm.names.len(),
                    "mappings": sm.mapping_count(),
                    "lines": sm.line_count(),
                });
                if let Some(check) = &debug_id {
                    obj["debugId"] = check.to_json();
                }
                println!("{}", serde_json::to_string_pretty(&obj).unwrap());
            } else {
                println!("Valid source map v3");
                println!(
                    "  {} sources, {} names, {} mappings across {} lines",
                    sm.sources.len(),
                    sm.names.len(),
                    sm.mapping_count(),
                    sm.line_count()
                );
                if let Some(check) = &debug_id {
                    check.print();
                }
            }
            Ok(debug_id.is_none_or(|check| check.passed()))
        }
        Err(e) => {
            if json {
                let obj = serde_json::json!({
                    "valid": false,
                    "error": format!("{e}"),
                });
                println!("{}", serde_json::to_string_pretty(&obj).unwrap());
            } else {
                eprintln!("Invalid source map: {e}");
            }
            Ok(false)
        }
    }
}

fn parse_bias(s: &str) -> Result<Bias, CliError> {
    match s {
        "glb" | "greatest-lower-bound" => Ok(Bias::GreatestLowerBound),
        "lub" | "least-upper-bound" => Ok(Bias::LeastUpperBound),
        _ => {
            Err(CliError::invalid_input(format!("invalid bias: {s} (expected \"glb\" or \"lub\")")))
        }
    }
}

type ContextLines<'a> = Option<(usize, usize, Vec<&'a str>)>;

fn lookup_context_lines<'a>(
    sm: &'a SourceMap,
    loc: &OriginalLocation,
    context: u32,
) -> ContextLines<'a> {
    if context == 0 {
        return None;
    }

    sm.sources_content.get(loc.source as usize).and_then(|c| c.as_ref()).and_then(|content| {
        let lines: Vec<&str> = content.lines().collect();
        let target = loc.line as usize;
        if target >= lines.len() {
            return None;
        }
        let start = target.saturating_sub(context as usize);
        let end = target.saturating_add(context as usize).saturating_add(1).min(lines.len());
        Some((start, target, lines[start..end].to_vec()))
    })
}

fn print_lookup_json(
    source: &str,
    loc: &OriginalLocation,
    name: Option<&str>,
    context_lines: &ContextLines<'_>,
) {
    let mut obj = serde_json::json!({
        "source": source,
        "line": loc.line,
        "column": loc.column,
        "name": name,
    });

    if let Some((start, target, lines)) = context_lines {
        let ctx: Vec<serde_json::Value> = lines
            .iter()
            .enumerate()
            .map(|(i, text)| {
                let line_num = *start + i;
                serde_json::json!({
                    "line": line_num,
                    "text": text,
                    "highlight": line_num == *target,
                })
            })
            .collect();
        obj["context"] = serde_json::json!(ctx);
    }

    println!("{}", serde_json::to_string_pretty(&obj).unwrap());
}

fn print_lookup_text(
    source: &str,
    loc: &OriginalLocation,
    name: Option<&str>,
    context_lines: &ContextLines<'_>,
) {
    println!("{source}:{line}:{col}", line = loc.line, col = loc.column);
    if let Some(name) = name {
        println!("  name: {name}");
    }

    if let Some((start, target, lines)) = context_lines {
        println!();
        let gutter_width = format!("{}", *start + lines.len()).len();
        for (i, text) in lines.iter().enumerate() {
            let line_num = *start + i;
            let marker = if line_num == *target { ">" } else { " " };
            println!("{marker} {line_num:>gutter_width$} | {text}", gutter_width = gutter_width);
        }
    }
}

fn cmd_lookup(
    file: &Path,
    line: u32,
    column: u32,
    bias: &str,
    context: u32,
    json: bool,
) -> Result<(), CliError> {
    let b = parse_bias(bias)?;
    let (sm, _) = parse_source_map(file)?;

    match sm.original_position_for_with_bias(line, column, b) {
        Some(loc) => {
            let source = sm.source(loc.source);
            let name = loc.name.map(|n| sm.name(n).to_string());
            let context_lines = lookup_context_lines(&sm, &loc, context);

            if json {
                print_lookup_json(source, &loc, name.as_deref(), &context_lines);
            } else {
                print_lookup_text(source, &loc, name.as_deref(), &context_lines);
            }
        }
        None => {
            return Err(CliError::not_found(format!("no mapping found for {line}:{column}")));
        }
    }

    Ok(())
}

fn cmd_resolve(
    file: &Path,
    source: &str,
    line: u32,
    column: u32,
    bias: &str,
    json: bool,
) -> Result<(), CliError> {
    let b = parse_bias(bias)?;
    reject_control_chars(source, "source")?;
    let (sm, _) = parse_source_map(file)?;

    match sm.generated_position_for_with_bias(source, line, column, b) {
        Some(loc) => {
            if json {
                let obj = serde_json::json!({
                    "line": loc.line,
                    "column": loc.column,
                });
                println!("{}", serde_json::to_string_pretty(&obj).unwrap());
            } else {
                println!("{}:{}", loc.line, loc.column);
            }
        }
        None => {
            return Err(CliError::not_found(format!(
                "no mapping found for {source}:{line}:{column}"
            )));
        }
    }

    Ok(())
}

fn cmd_decode(mappings: Option<String>, compact: bool) -> Result<(), CliError> {
    let input = match mappings {
        Some(m) => m,
        None => read_file_or_stdin(Path::new("-"))?.trim().to_string(),
    };

    reject_control_chars(&input, "mappings input")?;
    let decoded = decode(&input).map_err(|e| CliError::parse(format!("decode error: {e}")))?;
    let as_vecs: Vec<Vec<Vec<i64>>> = decoded
        .into_iter()
        .map(|line| line.into_iter().map(|seg| seg.to_vec()).collect())
        .collect();
    let json = if compact {
        serde_json::to_string(&as_vecs)
    } else {
        serde_json::to_string_pretty(&as_vecs)
    }
    .map_err(|e| CliError::parse(format!("JSON serialization error: {e}")))?;
    println!("{json}");
    Ok(())
}

fn cmd_encode(file: Option<PathBuf>, json: bool) -> Result<(), CliError> {
    let input = read_file_or_stdin(file.as_deref().unwrap_or_else(|| Path::new("-")))?;

    let raw: Vec<Vec<Vec<i64>>> =
        serde_json::from_str(&input).map_err(|e| CliError::parse(format!("invalid JSON: {e}")))?;
    let decoded: srcmap_codec::SourceMapMappings = raw
        .into_iter()
        .map(|line| line.into_iter().map(srcmap_codec::Segment::from).collect())
        .collect();
    let encoded = encode(&decoded);

    if json {
        let obj = serde_json::json!({ "vlq": encoded });
        println!("{}", serde_json::to_string_pretty(&obj).unwrap());
    } else {
        println!("{encoded}");
    }
    Ok(())
}

fn mapping_source_index(
    sm: &SourceMap,
    source_filter: &Option<String>,
) -> Result<Option<u32>, CliError> {
    if let Some(name) = source_filter {
        reject_control_chars(name, "source filter")?;
        return sm
            .source_index(name)
            .map(Some)
            .ok_or_else(|| CliError::not_found(format!("source not found: {name}")));
    }
    Ok(None)
}

fn print_mappings_json(
    sm: &SourceMap,
    filtered: &[&Mapping],
    total: usize,
    offset: usize,
    limit: usize,
) {
    let entries: Vec<serde_json::Value> = filtered
        .iter()
        .map(|m| {
            let source =
                if m.source != u32::MAX { Some(sm.source(m.source).to_string()) } else { None };
            let name = if m.name != u32::MAX { Some(sm.name(m.name).to_string()) } else { None };
            serde_json::json!({
                "generatedLine": m.generated_line,
                "generatedColumn": m.generated_column,
                "source": source,
                "originalLine": m.original_line,
                "originalColumn": m.original_column,
                "name": name,
                "isRangeMapping": m.is_range_mapping,
            })
        })
        .collect();

    let obj = serde_json::json!({
        "mappings": entries,
        "total": total,
        "offset": offset,
        "limit": limit,
        "hasMore": offset + filtered.len() < total,
    });
    println!("{}", serde_json::to_string_pretty(&obj).unwrap());
}

fn print_mappings_table(
    sm: &SourceMap,
    filtered: &[&Mapping],
    total: usize,
    offset: usize,
    limit: usize,
) {
    println!(
        "{:<8} {:<8} {:<30} {:<8} {:<8} {:<6} name",
        "gen.ln", "gen.col", "source", "orig.ln", "orig.col", "range"
    );
    println!("{:-<86}", "");
    for m in filtered {
        let source = if m.source != u32::MAX { sm.source(m.source) } else { "-" };
        let name = if m.name != u32::MAX { sm.name(m.name) } else { "" };
        let range_marker = if m.is_range_mapping { "R" } else { "" };
        println!(
            "{:<8} {:<8} {:<30} {:<8} {:<8} {:<6} {}",
            m.generated_line,
            m.generated_column,
            source,
            m.original_line,
            m.original_column,
            range_marker,
            name
        );
    }

    if offset + limit < total {
        println!();
        println!(
            "Showing {}-{} of {total}. Use --offset and --limit to paginate.",
            offset,
            offset + filtered.len()
        );
    }
}

fn cmd_mappings(
    file: &Path,
    source_filter: &Option<String>,
    limit: usize,
    offset: usize,
    json: bool,
) -> Result<(), CliError> {
    let (sm, _) = parse_source_map(file)?;

    let all = sm.all_mappings();
    let source_idx = mapping_source_index(&sm, source_filter)?;

    let total = if let Some(source_idx) = source_idx {
        all.iter().filter(|m| m.source == source_idx).count()
    } else {
        sm.mapping_count()
    };

    let filtered: Vec<_> = if let Some(source_idx) = source_idx {
        all.iter().filter(|m| m.source == source_idx).skip(offset).take(limit).collect()
    } else {
        all.iter().skip(offset).take(limit).collect()
    };

    if json {
        print_mappings_json(&sm, &filtered, total, offset, limit);
    } else {
        print_mappings_table(&sm, &filtered, total, offset, limit);
    }

    Ok(())
}

fn build_concat_map(
    files: &[PathBuf],
    file_name: Option<String>,
) -> Result<(String, SourceMap, Vec<serde_json::Value>), CliError> {
    let mut builder = ConcatBuilder::new(file_name);
    let mut line_offset: u32 = 0;
    let mut file_stats: Vec<serde_json::Value> = Vec::new();

    for path in files {
        let (sm, _) = parse_source_map(path)?;
        let lines = sm.line_count() as u32;
        let sources = sm.sources.len();
        let mappings = sm.mapping_count();
        builder.add_map(&sm, line_offset);
        file_stats.push(serde_json::json!({
            "file": path.display().to_string(),
            "sources": sources,
            "mappings": mappings,
            "lines": lines,
            "lineOffset": line_offset,
        }));
        line_offset += lines;
    }

    let map_json = builder.to_json();
    let result = SourceMap::from_json(&map_json)
        .map_err(|e| CliError::parse(format!("failed to parse generated map: {e}")))?;

    Ok((map_json, result, file_stats))
}

fn print_concat_dry_run(
    files_len: usize,
    result: &SourceMap,
    map_len: usize,
    file_stats: &[serde_json::Value],
    json: bool,
) {
    if json {
        let obj = serde_json::json!({
            "dryRun": true,
            "inputFiles": file_stats,
            "result": {
                "sources": result.sources.len(),
                "mappings": result.mapping_count(),
                "lines": result.line_count(),
                "fileSize": map_len,
            },
        });
        println!("{}", serde_json::to_string_pretty(&obj).unwrap());
    } else {
        eprintln!(
            "Dry run: would concatenate {} files → {} sources, {} mappings, {} lines ({})",
            files_len,
            result.sources.len(),
            result.mapping_count(),
            result.line_count(),
            format_size(map_len),
        );
    }
}

fn cmd_concat(
    files: &[PathBuf],
    output: &Option<PathBuf>,
    file_name: Option<String>,
    json: bool,
    dry_run: bool,
) -> Result<(), CliError> {
    if files.is_empty() {
        return Err(CliError::validation("at least one source map file is required"));
    }
    if let Some(path) = output {
        validate_output_path(path)?;
    }

    let (map_json, result, file_stats) = build_concat_map(files, file_name)?;

    if dry_run {
        print_concat_dry_run(files.len(), &result, map_json.len(), &file_stats, json);
        return Ok(());
    }

    if json {
        let obj = serde_json::json!({
            "inputFiles": file_stats,
            "result": {
                "sources": result.sources.len(),
                "mappings": result.mapping_count(),
                "lines": result.line_count(),
                "fileSize": map_json.len(),
            },
            "sourceMap": serde_json::from_str::<serde_json::Value>(&map_json).unwrap(),
        });
        write_output(output, &serde_json::to_string_pretty(&obj).unwrap())?;
    } else {
        write_output(output, &map_json)?;
        if output.is_some() {
            eprintln!(
                "Concatenated {} files: {} sources, {} mappings, {} lines",
                files.len(),
                result.sources.len(),
                result.mapping_count(),
                result.line_count()
            );
        }
    }

    Ok(())
}

fn parse_upstream_paths(
    upstreams: &[String],
) -> Result<std::collections::HashMap<String, PathBuf>, CliError> {
    let mut upstream_paths: std::collections::HashMap<String, PathBuf> =
        std::collections::HashMap::new();

    for entry in upstreams {
        let (source, path) = entry.split_once('=').ok_or_else(|| {
            CliError::validation(format!("invalid upstream format: {entry} (expected SOURCE=PATH)"))
        })?;
        reject_control_chars(source, "upstream source")?;
        upstream_paths.insert(source.to_string(), PathBuf::from(path));
    }

    Ok(upstream_paths)
}

/// Read and parse every `--upstream` map, so that a bad path fails the command.
fn load_explicit_upstreams(
    upstream_paths: &std::collections::HashMap<String, PathBuf>,
) -> Result<std::collections::HashMap<String, SourceMap>, CliError> {
    let mut explicit_maps = std::collections::HashMap::with_capacity(upstream_paths.len());
    for (source, path) in upstream_paths {
        let content = fs::read_to_string(path)
            .map_err(|e| CliError::io(format!("failed to read {}: {e}", path.display())))?;
        let sm = SourceMap::from_json(&content)
            .map_err(|e| CliError::parse(format!("invalid source map {}: {e}", path.display())))?;
        explicit_maps.insert(source.clone(), sm);
    }
    Ok(explicit_maps)
}

fn load_explicit_upstream(
    source: &str,
    explicit_maps: &std::collections::HashMap<String, SourceMap>,
    found_upstreams: &std::cell::RefCell<Vec<String>>,
) -> Option<SourceMap> {
    let sm = explicit_maps.get(source)?.clone();
    found_upstreams.borrow_mut().push(source.to_string());
    Some(sm)
}

/// Read `map_path` only when it canonicalizes to a location inside `search_dir`.
fn read_map_within(search_dir: &Path, map_path: &Path) -> Option<SourceMap> {
    let canonical = map_path.canonicalize().ok()?;
    if !canonical.starts_with(search_dir) {
        return None;
    }
    let content = fs::read_to_string(&canonical).ok()?;
    SourceMap::from_json(&content).ok()
}

fn load_directory_upstream(
    source: &str,
    search_dir: &Path,
    found_upstreams: &std::cell::RefCell<Vec<String>>,
) -> Option<SourceMap> {
    let sm =
        read_map_within(search_dir, &search_dir.join(format!("{source}.map"))).or_else(|| {
            let stem = Path::new(source).file_stem()?;
            read_map_within(search_dir, &search_dir.join(format!("{}.map", stem.to_string_lossy())))
        })?;
    found_upstreams.borrow_mut().push(source.to_string());
    Some(sm)
}

fn print_remap_dry_run(
    outer: &SourceMap,
    result: &SourceMap,
    found: &[String],
    skipped: &[String],
    json: bool,
) {
    if json {
        let obj = serde_json::json!({
            "dryRun": true,
            "outerSources": outer.sources.len(),
            "upstreamMapsFound": found,
            "skippedSources": skipped,
            "result": {
                "sources": result.sources.len(),
                "mappings": result.mapping_count(),
                "lines": result.line_count(),
            },
        });
        println!("{}", serde_json::to_string_pretty(&obj).unwrap());
    } else {
        eprintln!(
            "Dry run: would remap {} sources → {} upstream maps found",
            outer.sources.len(),
            found.len(),
        );
        if !skipped.is_empty() {
            eprintln!("  Skipped (invalid source names): {}", skipped.join(", "));
        }
        eprintln!(
            "  Result: {} sources, {} mappings, {} lines",
            result.sources.len(),
            result.mapping_count(),
            result.line_count(),
        );
    }
}

fn cmd_remap(
    file: &Path,
    dir: &Option<PathBuf>,
    upstreams: &[String],
    output: &Option<PathBuf>,
    json: bool,
    dry_run: bool,
) -> Result<(), CliError> {
    if let Some(path) = output {
        validate_output_path(path)?;
    }

    let (outer, _) = parse_source_map(file)?;

    let cwd = std::env::current_dir().map_err(|e| CliError::io(format!("cannot get cwd: {e}")))?;
    let safe_dir = if let Some(d) = dir { Some(validate_safe_path(d, &cwd)?) } else { None };

    let upstream_paths = parse_upstream_paths(upstreams)?;
    let explicit_maps = load_explicit_upstreams(&upstream_paths)?;

    let found_upstreams: std::cell::RefCell<Vec<String>> = std::cell::RefCell::new(Vec::new());
    let skipped_sources: std::cell::RefCell<Vec<String>> = std::cell::RefCell::new(Vec::new());

    let result = remap(&outer, |source| {
        // An empty source has no file name to look up.
        if source.is_empty() {
            return None;
        }

        if let Some(sm) = load_explicit_upstream(source, &explicit_maps, &found_upstreams) {
            return Some(sm);
        }

        if validate_source_name(source).is_err() {
            skipped_sources.borrow_mut().push(source.to_string());
            return None;
        }

        if let Some(ref search_dir) = safe_dir
            && let Some(sm) = load_directory_upstream(source, search_dir, &found_upstreams)
        {
            return Some(sm);
        }

        None
    });

    let found = found_upstreams.into_inner();
    let skipped = skipped_sources.into_inner();

    if dry_run {
        print_remap_dry_run(&outer, &result, &found, &skipped, json);
        return Ok(());
    }

    write_remap_output(output, json, &result, found, skipped)
}

fn write_remap_output(
    output: &Option<PathBuf>,
    json: bool,
    result: &SourceMap,
    found: Vec<String>,
    skipped: Vec<String>,
) -> Result<(), CliError> {
    let map_json = result.to_json();

    if json {
        let obj = serde_json::json!({
            "upstreamMapsFound": found,
            "skippedSources": skipped,
            "result": {
                "sources": result.sources.len(),
                "mappings": result.mapping_count(),
                "lines": result.line_count(),
                "fileSize": map_json.len(),
            },
            "sourceMap": serde_json::from_str::<serde_json::Value>(&map_json).unwrap(),
        });
        return write_output(output, &serde_json::to_string_pretty(&obj).unwrap());
    }

    write_output(output, &map_json)?;
    if output.is_some() {
        eprintln!(
            "Remapped: {} sources, {} mappings, {} lines",
            result.sources.len(),
            result.mapping_count(),
            result.line_count()
        );
    }

    Ok(())
}

fn cmd_symbolicate(
    file: &Path,
    dir: &Option<PathBuf>,
    maps: &[String],
    json: bool,
) -> Result<(), CliError> {
    let stack_input = read_file_or_stdin(file)?;

    let cwd = std::env::current_dir().map_err(|e| CliError::io(format!("cannot get cwd: {e}")))?;
    let safe_dir = if let Some(d) = dir { Some(validate_safe_path(d, &cwd)?) } else { None };

    let mut explicit_maps: std::collections::HashMap<String, SourceMap> =
        std::collections::HashMap::new();
    for entry in maps {
        let (source, path_str) = entry.split_once('=').ok_or_else(|| {
            CliError::validation(format!("invalid map format: {entry} (expected SOURCE=PATH)"))
        })?;
        let path = PathBuf::from(path_str);
        let content = fs::read_to_string(&path)
            .map_err(|e| CliError::io(format!("failed to read {}: {e}", path.display())))?;
        let sm = SourceMap::from_json(&content)
            .map_err(|e| CliError::parse(format!("invalid source map {}: {e}", path.display())))?;
        explicit_maps.insert(source.to_string(), sm);
    }

    let result = srcmap_symbolicate::symbolicate(&stack_input, |source| {
        if let Some(sm) = explicit_maps.get(source) {
            return Some(sm.clone());
        }
        let search_dir = safe_dir.as_ref()?;
        read_map_within(search_dir, &search_dir.join(format!("{source}.map")))
    });

    if json {
        println!("{}", srcmap_symbolicate::to_json(&result));
    } else {
        print!("{result}");
    }

    Ok(())
}

/// The text that the human output shows for a variable with the empty name.
/// The scopes decoder gives the empty name for an index past the end of `names`.
const NO_VARIABLE_NAME: &str = "<no name>";

fn format_scope_tree(scope: &srcmap_scopes::OriginalScope, indent: usize) {
    let pad = "  ".repeat(indent);
    let kind = scope.kind.as_deref().unwrap_or("?");
    let name = scope.name.as_deref().map(|n| format!(" \"{n}\"")).unwrap_or_default();
    let frame = if scope.is_stack_frame { " [frame]" } else { "" };
    println!(
        "{pad}{kind}{name}{frame}  {}:{}-{}:{}",
        scope.start.line, scope.start.column, scope.end.line, scope.end.column
    );
    if !scope.variables.is_empty() {
        let vars: Vec<&str> = scope
            .variables
            .iter()
            .map(|v| if v.is_empty() { NO_VARIABLE_NAME } else { v.as_str() })
            .collect();
        println!("{pad}  vars: {}", vars.join(", "));
    }
    for child in &scope.children {
        format_scope_tree(child, indent + 1);
    }
}

fn format_range_tree(range: &srcmap_scopes::GeneratedRange, sources: &[String], indent: usize) {
    let pad = "  ".repeat(indent);
    let frame = if range.is_stack_frame { " [frame]" } else { "" };
    let hidden = if range.is_hidden { " [hidden]" } else { "" };
    println!(
        "{pad}{}:{}-{}:{}{frame}{hidden}",
        range.start.line, range.start.column, range.end.line, range.end.column
    );
    if let Some(def) = range.definition {
        println!("{pad}  definition: source #{}, scope #{}", def.source_index, def.scope_index);
    }
    if let Some(ref cs) = range.call_site {
        let source = sources.get(cs.source_index as usize).map(|s| s.as_str()).unwrap_or("?");
        println!("{pad}  call site: {source}:{}:{}", cs.line, cs.column);
    }
    for binding in &range.bindings {
        match binding {
            srcmap_scopes::Binding::Expression(expr) => {
                println!("{pad}  binding: {expr}");
            }
            srcmap_scopes::Binding::Unavailable => {
                println!("{pad}  binding: <unavailable>");
            }
            srcmap_scopes::Binding::SubRanges(subs) => {
                for sub in subs {
                    let expr = sub.expression.as_deref().unwrap_or("<unavailable>");
                    println!("{pad}  binding: {expr} (from {}:{})", sub.from.line, sub.from.column);
                }
            }
        }
    }
    for child in &range.children {
        format_range_tree(child, sources, indent + 1);
    }
}

fn scope_to_json(scope: &srcmap_scopes::OriginalScope) -> serde_json::Value {
    serde_json::json!({
        "start": { "line": scope.start.line, "column": scope.start.column },
        "end": { "line": scope.end.line, "column": scope.end.column },
        "kind": scope.kind,
        "name": scope.name,
        "isStackFrame": scope.is_stack_frame,
        "variables": scope.variables,
        "children": scope.children.iter().map(scope_to_json).collect::<Vec<_>>(),
    })
}

fn range_to_json(range: &srcmap_scopes::GeneratedRange, sources: &[String]) -> serde_json::Value {
    let bindings: Vec<serde_json::Value> = range
        .bindings
        .iter()
        .map(|b| match b {
            srcmap_scopes::Binding::Expression(expr) => {
                serde_json::json!({ "expression": expr })
            }
            srcmap_scopes::Binding::Unavailable => {
                serde_json::json!({ "unavailable": true })
            }
            srcmap_scopes::Binding::SubRanges(subs) => {
                let entries: Vec<serde_json::Value> = subs
                    .iter()
                    .map(|s| {
                        serde_json::json!({
                            "expression": s.expression,
                            "from": { "line": s.from.line, "column": s.from.column },
                        })
                    })
                    .collect();
                serde_json::json!({ "subRanges": entries })
            }
        })
        .collect();

    let call_site = range.call_site.as_ref().map(|cs| {
        let source = sources.get(cs.source_index as usize).map(|s| s.as_str()).unwrap_or("?");
        serde_json::json!({
            "source": source,
            "line": cs.line,
            "column": cs.column,
        })
    });

    serde_json::json!({
        "start": { "line": range.start.line, "column": range.start.column },
        "end": { "line": range.end.line, "column": range.end.column },
        "isStackFrame": range.is_stack_frame,
        "isHidden": range.is_hidden,
        "definition": range.definition.map(|def| serde_json::json!({
            "sourceIndex": def.source_index,
            "scopeIndex": def.scope_index,
        })),
        "callSite": call_site,
        "bindings": bindings,
        "children": range.children.iter().map(|c| range_to_json(c, sources)).collect::<Vec<_>>(),
    })
}

fn cmd_scopes(file: &Path, json: bool) -> Result<(), CliError> {
    let (sm, _) = parse_source_map(file)?;

    let scopes = sm
        .scopes
        .as_ref()
        .ok_or_else(|| CliError::not_found("source map does not contain scopes data"))?;

    if json {
        let original: Vec<serde_json::Value> = scopes
            .scopes
            .iter()
            .enumerate()
            .flat_map(|(i, roots)| {
                let source = sm.sources.get(i).map(|s| s.as_str()).unwrap_or("?");
                // A source can have several root scopes. Each one is an entry.
                roots.iter().map(move |scope| {
                    serde_json::json!({
                        "source": source,
                        "sourceIndex": i,
                        "scope": scope_to_json(scope),
                    })
                })
            })
            .collect();

        let ranges: Vec<serde_json::Value> =
            scopes.ranges.iter().map(|r| range_to_json(r, &sm.sources)).collect();

        let obj = serde_json::json!({
            "originalScopes": original,
            "generatedRanges": ranges,
        });
        println!("{}", serde_json::to_string_pretty(&obj).unwrap());
    } else {
        let scope_count: usize = scopes.scopes.iter().filter(|roots| !roots.is_empty()).count();
        println!("Original scopes ({scope_count} sources with scopes):");
        for (i, roots) in scopes.scopes.iter().enumerate() {
            if roots.is_empty() {
                continue;
            }
            let source = sm.sources.get(i).map(|s| s.as_str()).unwrap_or("?");
            println!();
            println!("  [{i}] {source}:");
            for scope in roots {
                format_scope_tree(scope, 2);
            }
        }

        println!();
        println!("Generated ranges ({}):", scopes.ranges.len());
        for range in &scopes.ranges {
            println!();
            format_range_tree(range, &sm.sources, 1);
        }
    }

    Ok(())
}

fn validate_http_url(url: &Url) -> Result<(), CliError> {
    if !matches!(url.scheme(), "http" | "https") {
        return Err(CliError::invalid_input("URL must start with http:// or https://"));
    }
    Ok(())
}

fn parse_fetch_url(input: &str) -> Result<Url, CliError> {
    let url = Url::parse(input).map_err(|error| {
        CliError::invalid_input(format!(
            "URL must be a valid http:// or https:// URL, got {input:?}: {error}"
        ))
    })?;
    validate_http_url(&url)?;
    Ok(url)
}

fn write_fetch_output(
    output: &Dir,
    output_dir: &Path,
    filename: &str,
    content: &str,
) -> Result<PathBuf, CliError> {
    validate_url_filename(filename)?;
    let display_path = output_dir.join(filename);
    write_new_fetch_file(output, &display_path, filename, content.as_bytes(), |file, bytes| {
        file.write_all(bytes)
    })?;
    Ok(display_path)
}

fn write_new_fetch_file(
    output: &Dir,
    display_path: &Path,
    filename: &str,
    content: &[u8],
    write_content: impl FnOnce(&mut cap_std::fs::File, &[u8]) -> io::Result<()>,
) -> Result<(), CliError> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true).follow(FollowSymlinks::No);
    let mut file = output.open_with(filename, &options).map_err(|error| {
        CliError::io(format!("failed to create {}: {error}", display_path.display()))
    })?;
    if let Err(write_error) = write_content(&mut file, content) {
        drop(file);
        let cleanup_error = output
            .remove_file(filename)
            .err()
            .filter(|error| error.kind() != io::ErrorKind::NotFound);
        return if let Some(cleanup_error) = cleanup_error {
            Err(CliError::io(format!(
                "failed to write {}: {write_error}; failed to remove partial file: {cleanup_error}",
                display_path.display()
            )))
        } else {
            Err(CliError::io(format!("failed to write {}: {write_error}", display_path.display())))
        };
    }
    Ok(())
}

fn fetch_bundle(
    agent: &ureq::Agent,
    url: &Url,
    output: &Dir,
    output_dir: &Path,
    allow_cross_origin: bool,
) -> Result<(String, PathBuf, String, Url), CliError> {
    eprintln!("Fetching {url}...");
    let (final_url, bundle_body) = http_get(agent, url, allow_cross_origin)?;
    let bundle_filename = url_filename(&final_url)?;
    let bundle_path = write_fetch_output(output, output_dir, &bundle_filename, &bundle_body)?;
    eprintln!("  Saved {} ({})", bundle_path.display(), format_size(bundle_body.len()));

    Ok((bundle_filename, bundle_path, bundle_body, final_url))
}

fn save_inline_source_map(
    bundle_filename: &str,
    output: &Dir,
    output_dir: &Path,
    decoded_json: String,
) -> Result<(String, usize, String), CliError> {
    let map_filename = format!("{bundle_filename}.map");
    let map_path = write_fetch_output(output, output_dir, &map_filename, &decoded_json)?;
    eprintln!("  Saved {} (inline, {})", map_path.display(), format_size(decoded_json.len()));
    Ok((map_path.display().to_string(), decoded_json.len(), "inline".to_string()))
}

fn fetch_external_source_map(
    agent: &ureq::Agent,
    bundle_url: &Url,
    map_ref: &str,
    output: &Dir,
    output_dir: &Path,
    allow_cross_origin: bool,
) -> Result<(String, usize, String), CliError> {
    let map_url = resolve_source_map_url(bundle_url.as_str(), map_ref).ok_or_else(|| {
        CliError::fetch_error(format!("could not resolve source map URL: {map_ref}"))
    })?;
    let map_url = parse_fetch_url(&map_url)?;
    ensure_same_origin(bundle_url, &map_url, allow_cross_origin)?;
    eprintln!("Fetching {map_url}...");
    let (final_url, map_body) = http_get(agent, &map_url, allow_cross_origin)?;
    let map_filename = url_filename(&final_url)?;
    let map_path = write_fetch_output(output, output_dir, &map_filename, &map_body)?;
    eprintln!("  Saved {} ({})", map_path.display(), format_size(map_body.len()));
    Ok((map_path.display().to_string(), map_body.len(), final_url.to_string()))
}

fn conventional_source_map_url(bundle_url: &Url) -> Url {
    let mut map_url = bundle_url.clone();
    map_url.set_path(&format!("{}.map", bundle_url.path()));
    map_url.set_query(None);
    map_url.set_fragment(None);
    map_url
}

fn fetch_conventional_source_map(
    agent: &ureq::Agent,
    bundle_url: &Url,
    output: &Dir,
    output_dir: &Path,
    allow_cross_origin: bool,
) -> Result<Option<(String, usize, String)>, CliError> {
    let map_url = conventional_source_map_url(bundle_url);
    eprintln!("No sourceMappingURL found, trying {map_url}...");
    match http_get(agent, &map_url, allow_cross_origin) {
        Ok((final_url, map_body)) => {
            let map_filename = url_filename(&final_url)?;
            let map_path = write_fetch_output(output, output_dir, &map_filename, &map_body)?;
            eprintln!(
                "  Saved {} (convention, {})",
                map_path.display(),
                format_size(map_body.len())
            );
            Ok(Some((map_path.display().to_string(), map_body.len(), final_url.to_string())))
        }
        Err(HttpGetError::NotFound(_)) => {
            eprintln!("  No source map found");
            Ok(None)
        }
        Err(HttpGetError::Failure(error)) => Err(error),
    }
}

fn print_fetch_result(
    url: &str,
    bundle_path: &Path,
    bundle_len: usize,
    map_result: &Option<(String, usize, String)>,
    json: bool,
) {
    if json {
        let obj = serde_json::json!({
            "bundle": {
                "url": url,
                "file": bundle_path.display().to_string(),
                "size": bundle_len,
            },
            "sourceMap": map_result.as_ref().map(|(path, size, source_url)| {
                serde_json::json!({
                    "url": source_url,
                    "file": path,
                    "size": size,
                })
            }),
        });
        println!("{}", serde_json::to_string_pretty(&obj).unwrap());
    } else if map_result.is_none() {
        println!("Fetched {} (no source map found)", bundle_path.display());
    } else {
        println!("Done");
    }
}

fn cmd_fetch(
    url: &str,
    output: &Option<PathBuf>,
    allow_cross_origin: bool,
    json: bool,
) -> Result<(), CliError> {
    let url = parse_fetch_url(url)?;
    let agent = http_agent();

    let output_dir = output_dir_or_cwd(output)?;
    let output_handle = open_or_create_output_dir(&output_dir)?;
    let (bundle_filename, bundle_path, bundle_body, bundle_url) =
        fetch_bundle(&agent, &url, &output_handle, &output_dir, allow_cross_origin)?;

    let map_result = match parse_source_mapping_url(&bundle_body) {
        Some(SourceMappingUrl::Inline(decoded_json)) => Some(save_inline_source_map(
            &bundle_filename,
            &output_handle,
            &output_dir,
            decoded_json,
        )?),
        Some(SourceMappingUrl::External(ref map_ref)) => Some(fetch_external_source_map(
            &agent,
            &bundle_url,
            map_ref,
            &output_handle,
            &output_dir,
            allow_cross_origin,
        )?),
        None => fetch_conventional_source_map(
            &agent,
            &bundle_url,
            &output_handle,
            &output_dir,
            allow_cross_origin,
        )?,
    };

    print_fetch_result(bundle_url.as_str(), &bundle_path, bundle_body.len(), &map_result, json);

    Ok(())
}

fn extract_source_contents(
    sm: &SourceMap,
    output_dir: &Path,
) -> Result<(Vec<serde_json::Value>, Vec<String>), CliError> {
    let root = open_or_create_output_dir(output_dir)?;
    let mut extracted = Vec::new();
    let mut skipped = Vec::new();

    for (i, source_name) in sm.sources.iter().enumerate() {
        let content = match sm.sources_content.get(i).and_then(|c| c.as_ref()) {
            Some(c) => c,
            None => {
                skipped.push(source_name.clone());
                continue;
            }
        };

        let relative = match sanitize_source_path(source_name) {
            Ok(path) => path,
            Err(_) => {
                skipped.push(source_name.clone());
                continue;
            }
        };
        let target = match prepare_extraction_target(&root, output_dir, &relative)? {
            Some(target) => target,
            None => {
                skipped.push(source_name.clone());
                continue;
            }
        };
        let (mut file, target) = match create_extraction_file(target)? {
            Some(opened) => opened,
            None => {
                skipped.push(source_name.clone());
                continue;
            }
        };
        if let Err(error) = file.write_all(content.as_bytes()) {
            drop(file);
            let cleanup = target.parent.remove_file_or_symlink(&target.file_name);
            let cleanup_context = cleanup
                .err()
                .map(|cleanup_error| format!("; cleanup failed: {cleanup_error}"))
                .unwrap_or_default();
            return Err(CliError::io(format!(
                "failed to write {}: {error}{cleanup_context}",
                target.display_path.display()
            )));
        }

        extracted.push(serde_json::json!({
            "source": source_name,
            "file": target.display_path.display().to_string(),
            "size": content.len(),
        }));
    }

    Ok((extracted, skipped))
}

fn print_extracted_sources(
    sm: &SourceMap,
    output_dir: &Path,
    extracted: &[serde_json::Value],
    skipped: &[String],
) {
    println!(
        "Extracted {}/{} sources to {}",
        extracted.len(),
        sm.sources.len(),
        output_dir.display()
    );
    for entry in extracted {
        let source = entry["source"].as_str().unwrap();
        let size = entry["size"].as_u64().unwrap() as usize;
        println!("  {source} [{}]", format_size(size));
    }
    if !skipped.is_empty() {
        let suffix = if skipped.len() == 1 { "" } else { "s" };
        println!("Skipped {} source{suffix}", skipped.len());
    }
}

fn source_list_entries(sm: &SourceMap) -> Vec<serde_json::Value> {
    sm.sources
        .iter()
        .enumerate()
        .map(|(i, source)| {
            let content_size = sm.sources_content.get(i).and_then(|c| c.as_ref()).map(|c| c.len());
            let ignored = sm.ignore_list.contains(&(i as u32));

            serde_json::json!({
                "index": i,
                "source": source,
                "hasContent": content_size.is_some(),
                "contentSize": content_size,
                "ignored": ignored,
            })
        })
        .collect()
}

fn print_source_entries(sm: &SourceMap, entries: &[serde_json::Value]) {
    let with_content = entries.iter().filter(|e| e["hasContent"].as_bool() == Some(true)).count();
    println!("Sources ({}, {} with content):", sm.sources.len(), with_content);
    for entry in entries {
        let idx = entry["index"].as_u64().unwrap();
        let source = entry["source"].as_str().unwrap();
        let size_str = match entry["contentSize"].as_u64() {
            Some(size) => format!(" [{}]", format_size(size as usize)),
            None => " [no content]".to_string(),
        };
        let ignored = if entry["ignored"].as_bool() == Some(true) { " (ignored)" } else { "" };
        println!("  {idx}: {source}{size_str}{ignored}");
    }
}

fn cmd_sources(
    file: &Path,
    extract: bool,
    output: &Option<PathBuf>,
    json: bool,
) -> Result<(), CliError> {
    let (sm, _) = parse_source_map(file)?;
    if extract {
        let output_dir = output_dir_or_cwd(output)?;
        let (extracted, skipped) = extract_source_contents(&sm, &output_dir)?;

        if json {
            let obj = serde_json::json!({
                "extracted": extracted,
                "skipped": skipped,
                "total": sm.sources.len(),
            });
            println!("{}", serde_json::to_string_pretty(&obj).unwrap());
        } else {
            print_extracted_sources(&sm, &output_dir, &extracted, &skipped);
        }
    } else {
        let entries = source_list_entries(&sm);

        if json {
            let obj = serde_json::json!({
                "sources": entries,
                "total": sm.sources.len(),
                "withContent": entries.iter().filter(|e| e["hasContent"].as_bool() == Some(true)).count(),
            });
            println!("{}", serde_json::to_string_pretty(&obj).unwrap());
        } else {
            print_source_entries(&sm, &entries);
        }
    }

    Ok(())
}

fn schema_info_command() -> serde_json::Value {
    serde_json::json!({
        "name": "info",
        "description": "Show source map metadata and statistics",
        "args": [
            {"name": "file", "type": "path", "required": true, "description": "Source map file (use `-` for stdin)"}
        ],
        "flags": {
            "--json": {"type": "bool", "default": false, "description": "Output as JSON"}
        }
    })
}

fn schema_validate_command() -> serde_json::Value {
    serde_json::json!({
        "name": "validate",
        "description": "Validate a source map file and report structure",
        "args": [
            {"name": "file", "type": "path", "required": true, "description": "Source map file (use `-` for stdin)"}
        ],
        "flags": {
            "--generated": {"type": "path", "description": "Generated file. Compares its debugId comment with the debugId of the source map"},
            "--json": {"type": "bool", "default": false, "description": "Output as JSON"}
        },
        "exitCodes": {"0": "valid", "1": "invalid, error, or a debug ID that only one side has or that differs"}
    })
}

fn schema_lookup_command() -> serde_json::Value {
    serde_json::json!({
        "name": "lookup",
        "description": "Find original position for a generated position (forward mapping)",
        "args": [
            {"name": "file", "type": "path", "required": true, "description": "Source map file"},
            {"name": "line", "type": "u32", "required": true, "description": "Generated line (0-based)"},
            {"name": "column", "type": "u32", "required": true, "description": "Generated column (0-based)"}
        ],
        "flags": {
            "--bias": {"type": "string", "default": "glb", "description": "Search bias: glb (greatest lower bound) or lub (least upper bound)"},
            "--context": {"type": "u32", "default": 0, "description": "Number of context lines to show around the matched position"},
            "--json": {"type": "bool", "default": false, "description": "Output as JSON"}
        }
    })
}

fn schema_resolve_command() -> serde_json::Value {
    serde_json::json!({
        "name": "resolve",
        "description": "Find generated position for an original position (reverse mapping)",
        "args": [
            {"name": "file", "type": "path", "required": true, "description": "Source map file"},
            {"name": "line", "type": "u32", "required": true, "description": "Original line (0-based)"},
            {"name": "column", "type": "u32", "required": true, "description": "Original column (0-based)"}
        ],
        "flags": {
            "--source": {"type": "string", "required": true, "description": "Source filename to look up"},
            "--bias": {"type": "string", "default": "lub", "description": "Search bias: lub (least upper bound) or glb (greatest lower bound)"},
            "--json": {"type": "bool", "default": false, "description": "Output as JSON"}
        }
    })
}

fn schema_decode_command() -> serde_json::Value {
    serde_json::json!({
        "name": "decode",
        "description": "Decode a VLQ mappings string to JSON array",
        "args": [
            {"name": "mappings", "type": "string", "required": false, "description": "VLQ-encoded mappings string (reads stdin if omitted)"}
        ],
        "flags": {
            "--compact": {"type": "bool", "default": false, "description": "Output as compact single-line JSON"}
        }
    })
}

fn schema_encode_command() -> serde_json::Value {
    serde_json::json!({
        "name": "encode",
        "description": "Encode decoded mappings JSON back to a VLQ string",
        "args": [
            {"name": "file", "type": "path", "required": false, "description": "JSON file with decoded mappings (reads stdin if omitted)"}
        ],
        "flags": {
            "--json": {"type": "bool", "default": false, "description": "Wrap result in JSON object {\"vlq\": \"...\"}"}
        }
    })
}

fn schema_mappings_command() -> serde_json::Value {
    serde_json::json!({
        "name": "mappings",
        "description": "List all mappings in a source map with pagination",
        "args": [
            {"name": "file", "type": "path", "required": true, "description": "Source map file"}
        ],
        "flags": {
            "--source": {"type": "string", "required": false, "description": "Filter by source filename"},
            "--limit": {"type": "usize", "default": 50, "description": "Maximum number of mappings to show"},
            "--offset": {"type": "usize", "default": 0, "description": "Skip first N mappings"},
            "--json": {"type": "bool", "default": false, "description": "Output as JSON with pagination metadata"}
        }
    })
}

fn schema_concat_command() -> serde_json::Value {
    serde_json::json!({
        "name": "concat",
        "description": "Concatenate multiple source maps into one (mutating)",
        "args": [
            {"name": "files", "type": "path[]", "required": true, "description": "Source map files to concatenate (in order)"}
        ],
        "flags": {
            "-o, --output": {"type": "path", "required": false, "description": "Output file (stdout if omitted)"},
            "--file_name": {"type": "string", "required": false, "description": "Output filename to embed in the map"},
            "--json": {"type": "bool", "default": false, "description": "Output as JSON with metadata"},
            "--dry-run": {"type": "bool", "default": false, "description": "Validate and preview result without writing"}
        }
    })
}

fn schema_remap_command() -> serde_json::Value {
    serde_json::json!({
        "name": "remap",
        "description": "Compose/remap source maps through a transform chain (mutating)",
        "args": [
            {"name": "file", "type": "path", "required": true, "description": "Outer (final transform) source map"}
        ],
        "flags": {
            "--dir": {"type": "path", "required": false, "description": "Directory to search for upstream source maps"},
            "--upstream": {"type": "string[]", "required": false, "description": "Explicit upstream mappings (SOURCE=PATH pairs, repeatable)"},
            "-o, --output": {"type": "path", "required": false, "description": "Output file (stdout if omitted)"},
            "--json": {"type": "bool", "default": false, "description": "Output as JSON with metadata"},
            "--dry-run": {"type": "bool", "default": false, "description": "Validate and preview result without writing"}
        }
    })
}

fn schema_symbolicate_command() -> serde_json::Value {
    serde_json::json!({
        "name": "symbolicate",
        "description": "Symbolicate a stack trace using source maps",
        "args": [
            {"name": "file", "type": "path", "required": true, "description": "File containing the stack trace (use `-` for stdin)"}
        ],
        "flags": {
            "--dir": {"type": "path", "required": false, "description": "Directory to search for source maps"},
            "--map": {"type": "string[]", "required": false, "description": "Explicit source map files (SOURCE=PATH pairs, repeatable)"},
            "--json": {"type": "bool", "default": false, "description": "Output as JSON"}
        }
    })
}

fn schema_scopes_command() -> serde_json::Value {
    serde_json::json!({
        "name": "scopes",
        "description": "Inspect ECMA-426 scopes and variable bindings in a source map",
        "args": [
            {"name": "file", "type": "path", "required": true, "description": "Source map file"}
        ],
        "flags": {
            "--json": {"type": "bool", "default": false, "description": "Output as JSON"}
        }
    })
}

fn schema_fetch_command() -> serde_json::Value {
    serde_json::json!({
        "name": "fetch",
        "description": "Fetch a JavaScript/CSS bundle and its source map from a URL",
        "args": [
            {"name": "url", "type": "string", "required": true, "description": "URL of the JavaScript or CSS file"}
        ],
        "flags": {
            "-o, --output": {"type": "path", "required": false, "description": "Output directory (default: current directory)"},
            "--allow-cross-origin": {"type": "bool", "default": false, "description": "Allow redirects and source maps on a different origin"},
            "--json": {"type": "bool", "default": false, "description": "Output as JSON"}
        }
    })
}

fn schema_sources_command() -> serde_json::Value {
    serde_json::json!({
        "name": "sources",
        "description": "List or extract original sources embedded in a source map",
        "args": [
            {"name": "file", "type": "path", "required": true, "description": "Source map file"}
        ],
        "flags": {
            "--extract": {"type": "bool", "default": false, "description": "Extract sourcesContent to files on disk"},
            "-o, --output": {"type": "path", "required": false, "description": "Output directory for extracted files (default: current directory)"},
            "--json": {"type": "bool", "default": false, "description": "Output as JSON"}
        }
    })
}

fn schema_schema_command() -> serde_json::Value {
    serde_json::json!({
        "name": "schema",
        "description": "Describe all commands and their arguments as JSON (this output)",
        "args": [],
        "flags": {}
    })
}

fn cmd_schema() -> Result<(), CliError> {
    let schema = serde_json::json!({
        "name": "srcmap",
        "version": env!("CARGO_PKG_VERSION"),
        "description": "Inspect, validate, compose, and manipulate source maps",
        "note": "All line and column values are 0-based (ECMA-426 spec)",
        "globalFlags": {
            "--json": "Available on most commands. Outputs structured JSON instead of human-readable text. Errors are also returned as JSON when this flag is active.",
        },
        "commands": [
            schema_info_command(),
            schema_validate_command(),
            schema_lookup_command(),
            schema_resolve_command(),
            schema_decode_command(),
            schema_encode_command(),
            schema_mappings_command(),
            schema_concat_command(),
            schema_remap_command(),
            schema_symbolicate_command(),
            schema_scopes_command(),
            schema_fetch_command(),
            schema_sources_command(),
            schema_schema_command()
        ]
    });
    println!("{}", serde_json::to_string_pretty(&schema).unwrap());
    Ok(())
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let json_mode = command_json_mode(&cli.command);

    let result = match &cli.command {
        Command::Info { file, json } => cmd_info(file, *json),
        Command::Validate { file, generated, json } => {
            match cmd_validate(file, generated.as_deref(), *json) {
                Ok(true) => Ok(()),
                Ok(false) => return ExitCode::FAILURE,
                Err(e) => Err(e),
            }
        }
        Command::Lookup { file, line, column, bias, context, json } => {
            cmd_lookup(file, *line, *column, bias, *context, *json)
        }
        Command::Resolve { file, source, line, column, bias, json } => {
            cmd_resolve(file, source, *line, *column, bias, *json)
        }
        Command::Decode { mappings, compact } => cmd_decode(mappings.clone(), *compact),
        Command::Encode { file, json } => cmd_encode(file.clone(), *json),
        Command::Mappings { file, source, limit, offset, json } => {
            cmd_mappings(file, source, *limit, *offset, *json)
        }
        Command::Concat { files, output, file_name, json, dry_run } => {
            cmd_concat(files, output, file_name.clone(), *json, *dry_run)
        }
        Command::Remap { file, dir, upstreams, output, json, dry_run } => {
            cmd_remap(file, dir, upstreams, output, *json, *dry_run)
        }
        Command::Symbolicate { file, dir, maps, json } => cmd_symbolicate(file, dir, maps, *json),
        Command::Scopes { file, json } => cmd_scopes(file, *json),
        Command::Fetch { url, output, allow_cross_origin, json } => {
            cmd_fetch(url, output, *allow_cross_origin, *json)
        }
        Command::Sources { file, extract, output, json } => {
            cmd_sources(file, *extract, output, *json)
        }
        Command::Schema => cmd_schema(),
    };

    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            if json_mode {
                eprintln!("{}", e.to_json());
            } else {
                eprintln!("error: {}", e.message);
            }
            ExitCode::FAILURE
        }
    }
}

fn command_json_mode(command: &Command) -> bool {
    matches!(
        command,
        Command::Info { json: true, .. }
            | Command::Validate { json: true, .. }
            | Command::Lookup { json: true, .. }
            | Command::Resolve { json: true, .. }
            | Command::Encode { json: true, .. }
            | Command::Mappings { json: true, .. }
            | Command::Concat { json: true, .. }
            | Command::Remap { json: true, .. }
            | Command::Symbolicate { json: true, .. }
            | Command::Scopes { json: true, .. }
            | Command::Fetch { json: true, .. }
            | Command::Sources { json: true, .. }
    )
}

#[cfg(test)]
mod fetch_url_tests {
    use super::*;

    #[test]
    fn fetched_filename_validation_rejects_path_components() {
        for name in
            [".", "..", "nested/file.js", "nested\\file.js", "C:bundle.js", "bundle.js:payload"]
        {
            assert!(validate_url_filename(name).is_err(), "accepted unsafe filename {name:?}");
        }
    }

    #[test]
    fn fetched_filename_uses_only_the_final_path_segment() {
        let url = Url::parse("https://example.com/assets/bundle.js?build=1#fragment").unwrap();
        let filename = url_filename(&url).unwrap_or_else(|error| panic!("{}", error.message));
        assert_eq!(filename, "bundle.js");

        let directory_url = Url::parse("https://example.com/assets/").unwrap();
        let filename =
            url_filename(&directory_url).unwrap_or_else(|error| panic!("{}", error.message));
        assert_eq!(filename, "bundle.js");
    }

    #[test]
    fn failed_fetch_write_removes_partial_file() {
        let dir = tempfile::tempdir().unwrap();
        let output = Dir::open_ambient_dir(dir.path(), ambient_authority()).unwrap();
        let path = dir.path().join("bundle.js");
        let result =
            write_new_fetch_file(&output, &path, "bundle.js", b"complete content", |file, _| {
                file.write_all(b"partial")?;
                Err(io::Error::other("injected write failure"))
            });

        assert!(result.is_err());
        assert!(!path.exists());
    }

    #[cfg(unix)]
    #[test]
    fn fetch_output_handle_survives_directory_swap() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let output_dir = dir.path().join("output");
        let parked_dir = dir.path().join("parked");
        let outside_dir = dir.path().join("outside");
        fs::create_dir(&output_dir).unwrap();
        fs::create_dir(&outside_dir).unwrap();
        let output = Dir::open_ambient_dir(&output_dir, ambient_authority()).unwrap();
        write_fetch_output(&output, &output_dir, "bundle.js", "bundle")
            .unwrap_or_else(|error| panic!("{}", error.message));

        fs::rename(&output_dir, &parked_dir).unwrap();
        symlink(&outside_dir, &output_dir).unwrap();
        write_fetch_output(&output, &output_dir, "bundle.js.map", "contained")
            .unwrap_or_else(|error| panic!("{}", error.message));

        assert_eq!(fs::read_to_string(parked_dir.join("bundle.js")).unwrap(), "bundle");
        assert_eq!(fs::read_to_string(parked_dir.join("bundle.js.map")).unwrap(), "contained");
        assert_eq!(fs::read_dir(outside_dir).unwrap().count(), 0);
    }
}

#[cfg(all(test, unix))]
mod extraction_security_tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn extraction_parent_handle_survives_path_swap() {
        let dir = tempfile::tempdir().unwrap();
        let output_dir = dir.path().join("output");
        let raced_dir = output_dir.join("raced");
        let parked_dir = output_dir.join("parked");
        let outside_dir = dir.path().join("outside");
        fs::create_dir(&output_dir).unwrap();
        fs::create_dir(&raced_dir).unwrap();
        fs::create_dir(&outside_dir).unwrap();
        let root = Dir::open_ambient_dir(&output_dir, ambient_authority()).unwrap();
        let target = prepare_extraction_target(&root, &output_dir, Path::new("raced/source.ts"))
            .unwrap_or_else(|error| panic!("{}", error.message))
            .unwrap();

        fs::rename(&raced_dir, &parked_dir).unwrap();
        symlink(&outside_dir, &raced_dir).unwrap();
        let (mut file, target) = create_extraction_file(target)
            .unwrap_or_else(|error| panic!("{}", error.message))
            .unwrap();
        file.write_all(b"contained").unwrap();
        drop(file);

        assert_eq!(fs::read_to_string(parked_dir.join("source.ts")).unwrap(), "contained");
        assert_eq!(fs::read_dir(&outside_dir).unwrap().count(), 0);
        target.parent.remove_file_or_symlink(&target.file_name).unwrap();
        assert!(!parked_dir.join("source.ts").exists());
        assert_eq!(fs::read_dir(outside_dir).unwrap().count(), 0);
    }
}

#[cfg(test)]
mod tls_config_tests {
    use super::*;

    #[test]
    fn http_agent_prefers_hybrid_post_quantum_key_exchange() {
        let agent = http_agent();
        let provider = agent
            .config()
            .tls_config()
            .unversioned_rustls_crypto_provider()
            .as_ref()
            .expect("http_agent must configure an explicit rustls crypto provider");
        let first_kx = provider.kx_groups.first().map(|group| group.name());
        assert_eq!(first_kx, Some(rustls::NamedGroup::X25519MLKEM768));
    }
}
