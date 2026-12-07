use super::{
    ActiveChannel, AddRuntimeLibraryPath, Command, CompileOptions, Engine, EngineOptions,
    FragmentKind, Options, TruncateExt as _,
};
use crate::{
    context::{Context, invoke},
    data::{Crate, CrateName, PlusPrefixedToolchain, Version},
    diagnostic::{EmittedError, error, fmt},
    error::Result,
};
use std::{borrow::Cow, ffi::OsStr, io, path::PathBuf, string::FromUtf8Error};

impl Engine {
    pub(super) fn path(self, cx: Context<'_>) -> Result<PathBuf, QueryEnginePathError> {
        invoke!(cx.engine_path(self))
    }
}

/// Don't call this directly! Use [`Engine::path`] instead.
fn engine_path(engine: Engine, cx: Context<'_>) -> Result<PathBuf, QueryEnginePathError> {
    use QueryEnginePathError as Error;

    let name = engine.name();
    let toolchain = &cx.opts().toolchain;

    // FIXME: Ad-hoc. context::Options.toolchain should at least be made private and a method of
    //        the same name should be added that does this logic below if an engine is provided.
    //        If not, it should error out.
    if let Some(toolchain) = toolchain.as_ref().map(PlusPrefixedToolchain::unprefixed)
        && toolchain.as_encoded_bytes().starts_with(b"/")
    {
        // FIXME: Add disclaimer about rustup impl details
        return Ok(PathBuf::from_iter([toolchain, OsStr::new("bin"), OsStr::new(name)]));
    }

    let mut cmd = Command::rustup(cx);
    cmd.env("RUSTUP_AUTO_INSTALL", Some("0"));

    if let Some(toolchain) = toolchain {
        cmd.arg(toolchain.as_os_str());
    }

    cmd.arg("which");
    cmd.arg(name);

    // FIXME: Forward underlying IO error (we can't rn, it doesn't impl `Clone`).
    let mut output = cmd.execute_capturing_output().map_err(|_| Error::RustupSpawnFailure)?;

    if !output.status.success() {
        // I don't want to forward the verbose and roundabout error diagnostics.
        //
        // Sadly, rustup doesn't offer any mechanism to make it output machine-readable
        // and stable data. See also <https://github.com/rust-lang/rustup/issues/450>.
        //
        // So unfortunately we have no choice but to try parsing the stderr output
        // on a best effort basis. We attempt to find the most common cases of
        // failures in order to return a more concise error code.

        // FIXME: Avoid the need for `from_utf8`.
        if let Ok(stderr) = String::from_utf8(output.stderr)
            && let Some(line) = stderr.lines().next()
            && let Some(line) = line.strip_prefix("error: ")
        {
            if let Some(line) = line.strip_prefix("toolchain '")
                && line.ends_with("' is not installed")
            {
                return Err(Error::UnresolvedToolchain);
            }

            // If the toolchain in the override file is problematic.
            if let Some(line) = line.strip_prefix("custom toolchain '")
                && line.ends_with("' is not installed")
            {
                return Err(Error::UnresolvedToolchain);
            }

            if line.starts_with("not a file: ") {
                return Err(Error::UnresolvedComponent);
            }
        }

        return Err(Error::GenericRustupFailure);
    }

    output.stdout.truncate_ascii_end();
    let path = PathBuf::from(String::from_utf8(output.stdout).map_err(Error::InvalidPath)?);

    Ok(path)
}

#[derive(Clone)]
pub(crate) enum QueryEnginePathError {
    RustupSpawnFailure,
    UnresolvedToolchain,
    UnresolvedComponent,
    GenericRustupFailure,
    InvalidPath(FromUtf8Error),
}

impl QueryEnginePathError {
    // FIXME: Figure out how much into detail we want go and how to best word these.
    //        E.g., do we want to dump underlying IO errors and parts of stderr output?
    pub(crate) fn short_desc(self) -> &'static str {
        match self {
            Self::RustupSpawnFailure => "rustup unavailable",
            Self::GenericRustupFailure | Self::InvalidPath(_) => "rustup errored",
            Self::UnresolvedToolchain => "toolchain unresolved",
            Self::UnresolvedComponent => "component unresolved",
        }
    }

    pub(crate) fn emit(self, engine: Engine) -> EmittedError {
        let error = error(fmt!("failed to obtain path to {}", engine.name()));

        match self {
            // FIMXE: Print underlying IO error cause (we can't thread it thru rn cuz io::Error doesn't impl `Clone`
            //        but `Self` unfortunately requires `Clone` due to the "query system" impl needing it atm).
            Self::RustupSpawnFailure => error.note(fmt!("failed to execute rustup")),
            Self::UnresolvedToolchain => error.note(fmt!("the rustup toolchain is unresolved")),
            Self::UnresolvedComponent => error.note(fmt!("the rustup component is unresolved")),
            Self::GenericRustupFailure => error.note(fmt!("rustup exited unsuccessfully")),
            Self::InvalidPath(cause) => {
                error.note(fmt!("rustup provided a non-UTF-8 path: {cause}"))
            }
        }
        .done()
    }
}

impl Engine {
    pub(crate) fn version(
        self,
        cx: Context<'_>,
    ) -> Result<Version<String>, QueryEngineVersionError> {
        invoke!(cx.engine_version(self))
    }
}

/// Don't call this directly! Use [`Engine::version`] instead.
fn engine_version(
    engine: Engine,
    cx: Context<'_>,
) -> Result<Version<String>, QueryEngineVersionError> {
    // Reminder: You can set the env var `RUSTC_OVERRIDE_VERSION_STRING` to
    // overwrite the version output by rust{,do}c (for the purpose of testing).

    use QueryEngineVersionError as Error;

    let mut cmd = engine.command(cx, AddRuntimeLibraryPath::Yes).map_err(Error::EnginePathError)?;

    cmd.arg("-V");

    let mut output = cmd.execute_capturing_output().map_err(|_| Error::EngineSpawnFailure)?;

    if !output.status.success() {
        return Err(Error::EngineFailure);
    }

    output.stdout.truncate_ascii_end();
    let source = String::from_utf8(output.stdout).map_err(|_| Error::Malformed)?;

    // The name of the engine *has* to exist for the version string to be considered valid!
    let (name, source) = source.split_once(' ').ok_or(Error::Malformed)?;

    if name != engine.name_for_version_string() {
        return Err(Error::Malformed);
    }

    match source {
        // Output by the engine if bootstrap didn't provide a version.
        "unknown" => Err(Error::Unknown),
        // This may happen if env var `RUSTC_OVERRIDE_VERSION_STRING` exists and
        // contains an invalid version as the engine will output it verbatim.
        source => Version::parse(source).map(Version::into_owned).ok_or(Error::Malformed),
    }
}

#[derive(Clone)]
pub(crate) enum QueryEngineVersionError {
    EngineFailure,
    EnginePathError(QueryEnginePathError),
    EngineSpawnFailure,
    Malformed,
    Unknown,
}

impl QueryEngineVersionError {
    // FIXME: Figure out how much into detail we want go and how to best word these.
    //        E.g., do we want to dump underlying IO errors and parts of stderr output
    //        as emitted by `--version`?
    pub(crate) fn short_desc(self) -> &'static str {
        match self {
            Self::EnginePathError(error) => error.short_desc(),
            Self::Unknown => "unknown",
            Self::Malformed => "malformed",
            // FIXME: Print actual engine name
            Self::EngineFailure => "the underlying engine exited unsuccessfully",
            Self::EngineSpawnFailure => "failed to execute the underlying engine",
        }
    }
}
// FIXME: Document why querying rustc is needed at all.
pub(crate) fn crate_name<'a>(
    krate: Crate<'a>,
    opts: &Options<'_>,
    c_opts: CompileOptions,
    cx: Context<'_>,
) -> Result<CrateName<Cow<'a, str>>, QueryCrateNameError> {
    use QueryCrateNameError as Error;

    // If we've been explicitly given a crate name, just use it. It doesn't matter if it
    // doesn't match the `#![crate_name]` since we assume that callers of this function
    // have already tried executing the engine under the same configuration `(krate, opts)`
    // meaning we should've already bailed out on a mismatch reported by the engine.
    //
    // This isn't just a fast path: Querying rustc can fail in practice if the user has
    // provided us with an invalid configuration (1); this allows them to quickly suppress
    // this query by manually providing an "overwrite".
    if let Some(name) = krate.name {
        return Ok(name.map(Into::into));
    }

    // We wrap the source code in a main function so we *know* it can't override the crate name.
    if let FragmentKind::Expr = c_opts.fragment {
        return Ok(CrateName::FALLBACK.map(Into::into));
    }

    let e_opts = EngineOptions::Rustc(c_opts);

    let mut cmd = e_opts
        .engine()
        .command(cx, AddRuntimeLibraryPath::IfAncientVersion)
        .map_err(Error::EnginePathError)?;

    // FIXME: Make this function return a more structured error and then get rid of `Error::Other`.
    super::configure_early(&mut cmd, &e_opts, krate, opts, cx).map_err(Error::Other)?;

    cmd.arg("--print=crate-name");

    let mut output = cmd.execute_capturing_output().map_err(Error::RustcSpawnFailure)?;
    _ = output.stderr;

    if !output.status.success() {
        // (1) This likely means we passed incorrect flags to the rustc invocation which
        // can happen in practice if the user knowingly or unknowingly provided verbatim
        // flags that don't make sense for `rustc --print=crate-name`.
        //
        // A common example at the time of writing would be rustdoc tests using
        // `//@ compile-flags` for rustdoc-specific flags instead of `//@ doc-flags`.
        // See also <https://github.com/rust-lang/rust/issues/137442>.
        //
        // We (obviously) have to pass along any rustc-specific verbatim flags because
        // they could contain `--crate-name`, `--edition` (albeit master compiletest
        // actually rejects this since recently and we now need to do so, too, sadly
        // but we haven't yet) which influence the crate name.

        // // FIXME: Maybe forward rustc's stderr under `-vv` (`-vv` not allowed yet).
        return Err(Error::RustcFailure);
    }

    output.stdout.truncate_ascii_end();
    let name = String::from_utf8(output.stdout).map_err(Error::InvalidUtf8)?;

    CrateName::parse(name).map(|name| name.map(Into::into)).map_err(Error::InvalidCrateName)
}

pub(crate) enum QueryCrateNameError {
    EnginePathError(QueryEnginePathError),
    RustcSpawnFailure(io::Error),
    RustcFailure,
    InvalidUtf8(FromUtf8Error),
    InvalidCrateName(String),
    Other(crate::error::Error),
}

impl QueryCrateNameError {
    pub(crate) fn emit(self) -> EmittedError {
        let error = error(fmt!("failed to obtain the crate name from rustc"));

        match self {
            // FIXME: embed inner error inside the one above (indented)
            Self::EnginePathError(error) => return error.emit(Engine::Rustc),
            Self::RustcSpawnFailure(cause) => {
                error.note(fmt!("failed to execute `rustc`: {cause}"))
            }
            Self::RustcFailure => {
                // FIXME: Attempt to better explain what's going on, see (1).
                error
                    .note(fmt!(
                        "`rustc` exited unsuccessfully (likely due to invalid flags passed to it)"
                    ))
                    .help(fmt!("try rerunning with `-n<NAME>` set to bypass this logic"))
            }
            Self::InvalidUtf8(cause) => error.note(|p| {
                use std::io::Write as _;
                write!(p, "`rustc` provided `")?;
                p.write_all(cause.as_bytes())?;
                write!(p, "` which is not valid UTF-8")
            }),
            Self::InvalidCrateName(name) => {
                error.note(fmt!("`rustc` provided `{name}` which is not a valid crate name"))
            }
            Self::Other(error) => return error.emit(),
        }
        .done()
    }
}

pub(crate) fn active_channel(cx: Context<'_>) -> Result<Option<ActiveChannel>> {
    let mut cmd = Command::rustup(cx);
    if let Some(toolchain) = &cx.opts().toolchain {
        cmd.arg(toolchain.as_os_str());
    }
    cmd.arg("show");
    cmd.arg("active-toolchain");
    let output = cmd.execute_capturing_output()?;
    output.status.exit_ok().map_err(io::Error::other)?;
    Ok(output.stdout.split_once(|&char| char == b'-').and_then(|(channel, _)| {
        Some(match channel {
            b"stable" => ActiveChannel::Stable,
            b"beta" => ActiveChannel::Beta,
            b"nightly" => ActiveChannel::Nightly,
            _ => return None,
        })
    }))
}
