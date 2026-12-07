//! Low-level build routines.
//!
//! The high-level build operations are defined in [`crate::operate`].

use crate::{
    context::Context,
    data::{
        Channel, Crate, CrateName, CrateType, D, Date, DocBackend, Identity, PlusPrefixedToolchain,
        V, Version, VersionTriple,
    },
    diagnostic::{EmittedError, debug, error},
    error::Result,
    fmt,
    source::SourcePath,
    utility::small_fixed_map::SmallKey,
};
use anstyle::AnsiColor;
use command::Command;
use std::{
    borrow::Cow,
    cmp::Ordering,
    ffi::OsStr,
    fmt,
    io::{self, Write as _},
    path::{Path, PathBuf},
    process::ExitStatusError,
    string::FromUtf8Error,
};

mod command;
mod environment;

// FIXME: The name of this module doesn't make sense with the existence of `query_*`.

pub(crate) fn perform(
    e_opts: &EngineOptions<'_>,
    krate: Crate<'_>,
    opts: &Options<'_>,
    imply_u_opts: ImplyUnstableOptions,
    cx: Context<'_>,
) -> Result {
    let engine = e_opts.engine();

    let mut cmd = engine
        .command(cx, AddRuntimeLibraryPath::IfAncientVersion)
        .map_err(|error| error.emit(engine))?;
    configure_early(&mut cmd, e_opts, krate, opts, cx)?;
    configure_late(&mut cmd, engine, opts, imply_u_opts, cx)?;

    cmd.execute()?.exit_ok().map_err(io::Error::other)?;
    Ok(())
}

/// Don't call this directly! Use [`Engine::path`] instead.
fn query_engine_path(engine: Engine, cx: Context<'_>) -> Result<PathBuf, QueryEnginePathError> {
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

    fn emit(self, engine: Engine) -> EmittedError {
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

/// Don't call this directly! Use [`Engine::version`] instead.
fn query_engine_version(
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
pub(crate) fn query_crate_name<'a>(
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
    configure_early(&mut cmd, &e_opts, krate, opts, cx).map_err(Error::Other)?;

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

/// Configure the engine invocation with options that it needs very early
/// (i.e., during certain print requests).
fn configure_early<'cx>(
    cmd: &mut Command<'cx>,
    e_opts: &EngineOptions<'_>,
    krate: Crate<'_>,
    opts: &Options<'_>,
    cx: Context<'cx>,
) -> Result {
    let engine = e_opts.engine();

    match krate.path {
        Some(SourcePath::Regular(path)) => cmd.arg(path),
        Some(path @ SourcePath::Stdin) => {
            if let Some(file) = cx.map().get(path) {
                cmd.feed(transform_source(file.contents, e_opts));
            }
            cmd.arg("-")
        }
        None => {}
    }

    if let Some(name) = krate.name {
        cmd.arg("--crate-name");
        cmd.arg(name.as_str());
    }

    // FIXME: IINM older versions of rustdoc don't support this flag. Do something smarter
    //        in that case or at least emit a proper error diagnostic.
    if let Some(typ) = krate.typ {
        cmd.arg("--crate-type");
        cmd.arg(match typ {
            CrateType::Bin => "bin",
            CrateType::Lib => "lib",
            CrateType::ProcMacro => "proc-macro",
        });
    }

    // Regarding crate name querying, the edition is vital. After all,
    // rustc needs to parse the crate root to find `#![crate_name]`.
    if let Some(edition) = krate.edition {
        // FIXME: These dates and versions have been manually verified *with rustc*.
        //        It's possible that there are differences to rustdoc. Audit!
        let syntax = select_by_version(
            &[
                // <rust-lang/rust#50080>
                Candidate {
                    key: Syntax::Edition,
                    version: Some(V!(1, 27, 0)),
                    // The PR was merged on 2018-04-21T07:42Z.
                    // Thus, it would've likely made it into *nightly-2018-04-21.
                    // However, since some tools didn't build this nightly doesn't exist.
                    // In fact, nightly-2018-04-{20..26} don't exist,
                    // nightly-2018-04-27 is the first to feature `--edition`.
                    // Regardless, I like this more precise date better.
                    date: Some(D!(2018, 04, 21)),
                    stable: true,
                },
                // <rust-lang/rust#49035>
                Candidate {
                    key: Syntax::ZeeEdition,
                    version: Some(V!(1, 26, 0)),
                    date: Some(D!(2018, 03, 23)),
                    stable: false,
                },
                // <rust-lang/rust#48014>
                Candidate {
                    key: Syntax::ZeeEpoch,
                    version: Some(V!(1, 25, 0)),
                    date: Some(D!(2018, 02, 07)),
                    stable: false,
                },
            ],
            engine,
            "--edition",
            opts,
            cx,
        )??;

        match syntax {
            Syntax::Edition => cmd.args(["--edition", edition.to_str()]),
            Syntax::ZeeEdition => cmd.arg(format!("-Zedition={}", edition.to_str())),
            Syntax::ZeeEpoch => cmd.arg(format!("-Zepoch={}", edition.to_str())),
        };

        #[derive(Clone, Copy)]
        enum Syntax {
            Edition,
            ZeeEdition,
            ZeeEpoch,
        }
    }

    // Regarding crate name querying, let's better honor this option
    // since it may significantly affect rustc's behavior.
    if let Some(identity) = opts.b_opts.identity {
        configure_forced_identity(cmd, identity, e_opts, opts, cx)?;
    }

    configure_v_opts(cmd, &opts.v_opts);
    configure_e_opts(cmd, e_opts, opts, cx)?;

    if let Some(opts) = e_opts.engine().env_opts() {
        cmd.args(opts);
    }

    Ok(())
}

/// Configure the engine invocation with options that it doesn't need early
/// (i.e., during certain print requests).
fn configure_late(
    cmd: &mut Command<'_>,
    engine: Engine,
    opts: &Options<'_>,
    imply_u_opts: ImplyUnstableOptions,
    cx: Context<'_>,
) -> Result {
    // The crate name can't depend on any dependency crates, it's fine to skip this.
    // The opposite used to be the case actually prior to rust-lang/rust#117584.
    // E.g., via `#![crate_name = dependency::generate!()]`.
    // This no longer works and will be a hard error soon (rust-lang/rust#127581).
    // Lastly, it's impossible for a macro to generate inner attributes (rust-lang/rust#66920)
    // and even if that were to change at some point, rustc will never expand macros
    // in order to find `#![crate_name]` (ruled by T-lang).

    match engine {
        // FIXME: Only add this when smh. requested by `operate`.
        Engine::ClippyDriver | Engine::Rustc | Engine::Rustdoc => cmd.arg("-Lcrate=."),
        Engine::Rustfmt => {}
    }

    for ext in &opts.b_opts.extern_crates {
        cmd.arg("--extern");
        cmd.arg(ext);
    }

    // The crate name can't depend on any cfgs, it's fine to skip this.
    // In the past this wasn't really the case but since 1.83
    // `#[cfg_attr(…, crate_name = "…")]` is a hard error (if the spec holds).
    // See also rust-lang/rust#91632.
    for cfg in &opts.b_opts.cfgs {
        cmd.arg("--cfg");
        cmd.arg(cfg);
    }

    configure_unstable_features(cmd, &opts.b_opts.unstable_features, engine, opts, cx)?;

    if opts.b_opts.suppress_lints {
        cmd.arg("--cap-lints=allow");
    }

    if opts.b_opts.internals {
        cmd.arg(select_by_version(
            &[
                // <rust-lang/rust#119129>
                Candidate {
                    key: "-Zverbose-internals",
                    version: Some(V!(1, 77, 0)),
                    date: Some(D!(2023, 12, 26)),
                    stable: false,
                },
                // 1.0.0, possibly earlier
                Candidate { key: "-Zverbose", version: None, date: None, stable: false },
            ],
            engine,
            "--internals",
            opts,
            cx,
        )??);
    }

    if opts.b_opts.no_dedupe {
        cmd.arg("-Zdeduplicate-diagnostics=no");
    }

    if opts.b_opts.no_backtrace {
        cmd.env("RUST_BACKTRACE", Some("0"));
    }

    // The logging output would just get thrown away.
    if let Some(filter) = &opts.b_opts.log
        && let Some(key) = engine.logging_env_key()
    {
        cmd.env(key, Some(filter));
    }

    if let ImplyUnstableOptions::Yes = imply_u_opts
        && match probe_identity(opts) {
            Identity::True => engine.version(cx).is_ok_and(|v| v.channel.allows_unstable()),
            Identity::Stable => false,
            Identity::Nightly => true,
        }
    {
        cmd.arg("-Zunstable-options");
    }

    Ok(())
}

fn configure_v_opts(cmd: &mut Command<'_>, v_opts: &VerbatimOptions<'_>) {
    v_opts.variables.iter().for_each(|&(key, value)| cmd.env(key, value));
    // FIXME: This comment is out of context now
    // Regardin crate name querying,...
    // It's vital that we pass through verbatim arguments when querying the crate name as they might
    // contain impactful options like `--crate-name …`, `-Zcrate-attr=crate_name(…)`, or `--edition …`.
    cmd.args(&v_opts.arguments);
}

// FIXME: As this one is called in "configure_early", this is effectively "configure_early_e_opts"
// but I'm pretty sure that most of these options aren't needed early...
fn configure_e_opts(
    cmd: &mut Command<'_>,
    e_opts: &EngineOptions<'_>,
    opts: &Options<'_>,
    cx: Context<'_>,
) -> Result {
    match e_opts {
        EngineOptions::ClippyDriver => Ok(()),
        EngineOptions::Rustc(c_opts) => configure_c_opts(cmd, c_opts, opts, cx),
        EngineOptions::Rustdoc(d_opts) => configure_d_opts(cmd, d_opts, opts, cx),
        EngineOptions::Rustfmt => Ok(()),
    }
}

fn configure_c_opts(
    cmd: &mut Command<'_>,
    c_opts: &CompileOptions,
    opts: &Options<'_>,
    cx: Context<'_>,
) -> Result {
    match c_opts.fragment {
        FragmentKind::File => {}
        FragmentKind::Expr => {
            // These work just fine on stable toolchains, too, so we don't need to account for that.
            cmd.env("UNSTABLE_RUSTDOC_TEST_PATH", Some("")); // necessary to override the line
            cmd.env("UNSTABLE_RUSTDOC_TEST_LINE", Some("-1")); // hide extra line added by `transform_source`
            cmd.arg("--error-format=short");
        }
    }

    if c_opts.check_only {
        // FIXME: Should we `-o $null` smh?
        cmd.arg("--emit=metadata");
    }

    if let Some(shallowness) = c_opts.shallowness {
        configure_shallowness(cmd, shallowness, opts, cx)?;
    }

    if let Some(ir) = c_opts.dump {
        let select = |candidates: &[_]| -> Result<_> {
            Ok(select_by_version(
                &candidates
                    .iter()
                    .map(|&(key, version, date)| Candidate { key, version, date, stable: false })
                    .collect::<Vec<_>>(),
                Engine::Rustc,
                "--dump",
                opts,
                cx,
            )??)
        };

        cmd.arg(match ir {
            Ir::Ast => select(&[
                // <rust-lang/rust#82304>
                ("-Zunpretty=ast-tree", Some(V!(1, 52, 0)), Some(D!(2021, 03, 04))),
                ("-Zast-json-noexpand", None, None),
            ])?,
            Ir::Astpp => "-Zunpretty=normal",
            Ir::Xast => select(&[
                // <rust-lang/rust#82304>
                ("-Zunpretty=ast-tree,expanded", Some(V!(1, 52, 0)), Some(D!(2021, 03, 04))),
                ("-Zast-json", None, None),
            ])?,
            Ir::Xastpp => "-Zunpretty=expanded",
            Ir::Hir => "-Zunpretty=hir-tree",
            Ir::Hirpp => "-Zunpretty=hir",
            Ir::Thir => "-Zunpretty=thir-tree",
            // FIXME: Use `-Zdump-mir=…` in older versions (e.g., 1.40)
            Ir::Mir => "-Zunpretty=mir",
            Ir::Lir => "--emit=llvm-ir=-",
            Ir::Asm => "--emit=asm=-",
        });
    }

    Ok(())
}

fn configure_d_opts(
    cmd: &mut Command<'_>,
    d_opts: &DocOptions<'_>,
    opts: &Options<'_>,
    cx: Context<'_>,
) -> Result {
    if let DocBackend::Json = d_opts.backend {
        cmd.arg("--output-format=json");
    }

    if let Some(crate_version) = &d_opts.crate_version {
        cmd.arg("--crate-version");
        cmd.arg(crate_version);
    }

    if d_opts.private {
        cmd.arg("--document-private-items");
    }

    if d_opts.hidden {
        cmd.arg("--document-hidden-items");
    }

    if d_opts.layout {
        cmd.arg("--show-type-layout");
    }

    if d_opts.link_to_def {
        cmd.arg("--generate-link-to-definition");
    }

    if d_opts.normalize {
        cmd.arg("-Znormalize-docs");
    }

    if let Some(theme) = &d_opts.theme {
        const DEFAULT_THEME: &str = "ayu"; // personal preference

        // FIXME: Account for the period of time in which `--default-theme` didn't work due to a bug:
        //        <https://github.com/rust-lang/rust/issues/87263>.
        match select_by_version(
            &[
                // <rust-lang/rust#79642>
                Candidate {
                    key: "--default-theme",
                    version: Some(V!(1, 51, 0)),
                    date: Some(D!(2020, 12, 27)),
                    stable: true,
                },
                // <rust-lang/rust#77213>
                Candidate {
                    key: "--default-theme",
                    version: Some(V!(1, 49, 0)),
                    date: Some(D!(2020, 10, 29)),
                    stable: false,
                },
            ],
            Engine::Rustdoc,
            "--theme",
            opts,
            cx,
        )? {
            Ok(opt) => {
                cmd.arg(opt);
                cmd.arg(match theme {
                    Theme::Default => DEFAULT_THEME,
                    Theme::Fixed(theme) => theme,
                });
            }
            Err(error) => match theme {
                Theme::Default => {}
                Theme::Fixed(_) => return Err(error.into()),
            },
        }
    }

    cmd.args(&d_opts.v_opts.arguments);

    Ok(())
}

fn configure_unstable_features(
    cmd: &mut Command<'_>,
    features: &[Feature],
    engine: Engine,
    opts: &Options<'_>,
    cx: Context<'_>,
) -> Result {
    let select = |candidates: &[_]| -> Result<_> {
        Ok(select_by_version(
            &candidates
                .iter()
                .map(|&(key, version, date)| Candidate { key, version, date, stable: false })
                .collect::<Vec<_>>(),
            engine,
            "--feature",
            opts,
            cx,
        )??)
    };

    for feature in features {
        let feature = match &feature.feat_or_feat_shorthand {
            "ace" => "associated_const_equality",
            "acp" | "adt" => "adt_const_params",
            "afidt" => "async_fn_in_dyn_trait",
            "ast" => "arbitrary_self_types",
            "at" | "auto_trait" => "auto_traits",
            "atd" => "associated_type_defaults",
            "bs" => "builtin_syntax",
            "cia" => "custom_inner_attributes",
            "clb" => "closure_lifetime_binder",
            "co" => "coroutines",
            "cptt" => "const_param_ty_trait",
            "cta" => "checked_type_aliases",
            "cti" => "const_trait_impl",
            "dm" => "decl_macro",
            "dp" => "deref_patterns",
            "dfv" => "default_field_values",
            "ec" => "ergonomic_clones",
            "eii" => "extern_item_impls",
            "et" => "extern_types",
            "faf" => "final_associated_functions",
            "fd" => "fn_delegation",
            "fk" => "forced_keywords",
            "fp" => "field_projections",
            "frtr" | "frt" => "field_representing_type_raw",
            "gca" => select(&[
                // <rust-lang/rust#163306>
                ("gca_const_items", Some(V!(1, 100, 0)), Some(D!(2026, 09, 25))),
                ("generic_const_args", None, None),
            ])?,
            "gcamla" => "gca_macroless_args",
            "gcamli" => "gca_macroless_items",
            "gce" => "generic_const_exprs",
            "gci" => "generic_const_items",
            "gcpt" | "gcg" => "generic_const_parameter_types",
            "gen" => "gen_blocks",
            "gpt" => "generic_pattern_types",
            "iat" => "inherent_associated_types",
            "ir" => "impl_restriction",
            "is" => "internal_syntax",
            "itaf" => "import_trait_associated_functions",
            "itiat" | "atpit" => "impl_trait_in_assoc_type",
            "itib" => "impl_trait_in_bindings",
            "itiftr" => "impl_trait_in_fn_trait_return",
            "li" => "lang_items",
            "lta" => "lazy_type_alias",
            "macp" | "madt" => "min_adt_const_params",
            "me" => "move_expr",
            "mgca" => select(&[
                // <rust-lang/rust#163306>
                ("gca_min_const_items", Some(V!(1, 100, 0)), Some(D!(2026, 09, 25))),
                ("min_generic_const_args", None, None),
            ])?,
            "mlgca" => select(&[
                // <rust-lang/rust#163306>
                ("gca_macroless_args", Some(V!(1, 100, 0)), Some(D!(2026, 09, 25))),
                ("macroless_generic_const_args", None, None),
            ])?,
            "mmb" => "more_maybe_bounds",
            "mme" => "macro_metavar_expr",
            "mmec" => "macro_metavar_expr_concat",
            "mqp" => "more_qualified_paths",
            "ms" => "min_specialization",
            "mta" => "marker_trait_attr",
            "nb" => "negative_bounds",
            "nftp" => "named_fn_trait_parameters",
            "ni" => "negative_impls",
            "nlb" => "non_lifetime_binders",
            "np" => "never_patterns",
            "nt" => "never_type",
            "pmh" => "proc_macro_hygiene",
            "pt" => "pattern_types",
            "ra" | "rustc_attr" => "rustc_attrs",
            "rtn" => "return_type_notation",
            "s" => "specialization",
            "sa" => "staged_api",
            "sea" => "stmt_expr_attributes",
            "sh" => "sized_hierarchy",
            "sis" => "supertrait_item_shadowing",
            "ta" | "trait_aliases" => "trait_alias",
            "tait" => "type_alias_impl_trait",
            "tb" => "trivial_bounds",
            "try" => "try_blocks",
            "tcsu" => "type_changing_struct_update",
            "uc" => "unboxed_closures",
            "ucp" => "unsized_const_params",
            "uf" => "unsafe_fields",
            "wca" => "where_clause_attrs",
            "wnc" => "with_negative_coherence",
            feature => feature,
        };

        register_crate_attr(cmd, format_args!("feature({feature})"));
    }

    Ok(())
}

fn configure_shallowness(
    cmd: &mut Command<'_>,
    shallowness: Shallowness,
    opts: &Options<'_>,
    cx: Context<'_>,
) -> Result {
    match shallowness {
        Shallowness::ParseOnly => {
            cmd.arg(select_by_version(
                &[
                    // <rust-lang/rust#133590>
                    Candidate {
                        key: "-Zparse-crate-root-only",
                        version: Some(V!(1, 85, 0)),
                        date: Some(D!(2024, 11, 29)),
                        stable: false,
                    },
                    // 1.0.0, possibly earlier
                    Candidate { key: "-Zparse-only", version: None, date: None, stable: false },
                ],
                Engine::Rustc,
                "--shallow",
                opts,
                cx,
            )??);
        }
        Shallowness::CfgFalse => {
            // NOTE: We use `any()` over `false` to also support older engines. For simplicity, we do
            //       so unconditionally instead of querying the version of the underlying engine.
            register_crate_attr(cmd, format_args!("cfg(any())"));
        }
    }

    Ok(())
}

fn register_crate_attr(cmd: &mut Command<'_>, args: fmt::Arguments<'_>) {
    // NOTE: If <https://github.com/rust-lang/rfcs/pull/3791> gets accepted and implemented,
    //       we need to start switching on the version and change the lowering.
    // Indeed, the `=` is required.
    cmd.arg(format!("-Zcrate-attr={args}"));
}

fn configure_forced_identity(
    cmd: &mut Command<'_>,
    identity: Identity,
    e_opts: &EngineOptions<'_>,
    opts: &Options<'_>,
    cx: Context<'_>,
) -> Result {
    let engine = e_opts.engine();

    const KEY: &str = "RUSTC_BOOTSTRAP";
    const LEGACY_KEY: &str = "RUSTC_BOOTSTRAP_KEY";

    let (key, value) = match identity {
        Identity::True => {
            // Forcing the true identity isn't a no-op, we want to overwrite any previously set value.
            (KEY, "0")
        }
        Identity::Stable => {
            select_by_version(
                &[
                    // <rust-lang/rust#132993>
                    Candidate {
                        key: (),
                        version: Some(V!(1, 84, 0)),
                        date: Some(D!(2024, 11, 18)),
                        stable: true,
                    },
                ],
                engine,
                "--identity",
                opts,
                cx,
            )??;

            (KEY, "-1")
        }
        Identity::Nightly => {
            let version = version_for_opt(engine, "--identity", cx)?;

            match version.channel {
                Channel::Stable | Channel::Beta { .. } => {
                    if version.triple >= V!(1, 13, 0) {
                        cmd.env(KEY, Some("1"));
                        return Ok(());
                    }

                    // FIXME
                    if let Channel::Beta { .. } = version.channel {
                        return Err(error(fmt!(
                            "`--identity` not supported for this engine version yet"
                        ))
                        .done()
                        .into());
                    }

                    let secret = match version.triple {
                        V!(1, 12, 1) => Some("5c6cf767"),
                        V!(1, 12, 0) => Some("40393716"),
                        V!(1, 11, 0) => Some("39b92f95"),
                        V!(1, 10, 0) => Some("e8edd0fd"),
                        V!(1, 9, 0) => Some("d16b8f0e"),
                        _ => None,
                    };
                    if let Some(secret) = secret {
                        cmd.env(LEGACY_KEY, Some(secret));
                        return Ok(());
                    }

                    let secret = match env!("TARGET") {
                        "i686-apple-darwin" => match version.triple {
                            V!(1, 8, 0) => Some("20:35:17"),
                            V!(1, 7, 0) => Some("14:43:27"),
                            V!(1, 6, 0) => Some("22:32:00"),
                            V!(1, 5, 0) => Some("12:56:42"),
                            V!(1, 4, 0) => Some("17:59:31"),
                            V!(1, 3, 0) => Some("18:31:05"),
                            V!(1, 2, 0) => Some("12:39:02"),
                            V!(1, 1, 0) => Some("15:33:59"),
                            V!(1, 0, 0) => Some("23:48:08"),
                            _ => None,
                        },
                        "i686-pc-windows-gnu" => match version.triple {
                            V!(1, 8, 0) => Some("02:02:44"),
                            V!(1, 7, 0) => Some("20:51:13"),
                            V!(1, 6, 0) => Some("05:09:34"),
                            V!(1, 5, 0) => Some("20:19:25"),
                            V!(1, 4, 0) => Some("01:10:16"),
                            V!(1, 3, 0) => Some("23:02:03"),
                            V!(1, 2, 0) => Some("19:30:08"),
                            V!(1, 1, 0) => Some("22:37:00"),
                            V!(1, 0, 0) => Some("03:16:56"),
                            _ => None,
                        },
                        "i686-pc-windows-msvc" => match version.triple {
                            V!(1, 8, 0) => Some("02:41:27"),
                            V!(1, 7, 0) => Some("21:22:29"),
                            V!(1, 6, 0) => Some("05:06:32"),
                            V!(1, 5, 0) => Some("20:25:57"),
                            V!(1, 4, 0) => Some("01:17:17"),
                            V!(1, 3, 0) => Some("23:13:14"),
                            _ => None,
                        },
                        "i686-unknown-linux-gnu" => match version.triple {
                            V!(1, 8, 0) => Some("00:35:12"),
                            V!(1, 7, 0) => Some("19:18:56"),
                            V!(1, 6, 0) => Some("03:37:53"),
                            V!(1, 5, 0) => Some("20:19:00"),
                            V!(1, 4, 0) => Some("01:09:53"),
                            V!(1, 3, 0) => Some("17:28:44"),
                            V!(1, 2, 0) => Some("15:28:50"),
                            V!(1, 1, 0) => Some("18:30:38"),
                            V!(1, 0, 0) => Some("23:11:01"),
                            _ => None,
                        },
                        "x86_64-apple-darwin" => match version.triple {
                            V!(1, 8, 0) => Some("20:35:17"),
                            V!(1, 7, 0) => Some("14:43:27"),
                            V!(1, 6, 0) => Some("22:32:00"),
                            V!(1, 5, 0) => Some("12:56:42"),
                            V!(1, 4, 0) => Some("17:59:31"),
                            V!(1, 3, 0) => Some("18:31:05"),
                            V!(1, 2, 0) => Some("12:39:02"),
                            V!(1, 1, 0) => Some("15:33:59"),
                            V!(1, 0, 0) => Some("23:48:08"),
                            _ => None,
                        },
                        "x86_64-pc-windows-gnu" => match version.triple {
                            V!(1, 8, 0) => Some("01:24:47"),
                            V!(1, 7, 0) => Some("20:14:14"),
                            V!(1, 6, 0) => Some("04:38:36"),
                            V!(1, 5, 0) => Some("20:09:48"),
                            V!(1, 4, 0) => Some("00:59:29"),
                            V!(1, 3, 0) => Some("22:46:18"),
                            V!(1, 2, 0) => Some("19:26:24"),
                            V!(1, 1, 0) => Some("22:37:18"),
                            V!(1, 0, 0) => Some("03:14:30"),
                            _ => None,
                        },
                        "x86_64-pc-windows-msvc" => match version.triple {
                            V!(1, 8, 0) => Some("00:40:16"),
                            V!(1, 7, 0) => Some("20:07:20"),
                            V!(1, 6, 0) => Some("04:33:40"),
                            V!(1, 5, 0) => Some("20:05:26"),
                            V!(1, 4, 0) => Some("00:55:28"),
                            V!(1, 3, 0) => Some("22:37:41"),
                            V!(1, 2, 0) => Some("19:22:25"),
                            _ => None,
                        },
                        "x86_64-unknown-linux-gnu" => match version.triple {
                            V!(1, 8, 0) => Some("00:35:12"),
                            V!(1, 7, 0) => Some("19:18:56"),
                            V!(1, 6, 0) => Some("03:37:53"),
                            V!(1, 5, 0) => Some("20:19:00"),
                            V!(1, 4, 0) => Some("01:09:53"),
                            V!(1, 3, 0) => Some("17:28:44"),
                            V!(1, 2, 0) => Some("15:28:50"),
                            V!(1, 1, 0) => Some("18:30:38"),
                            V!(1, 0, 0) => Some("23:11:01"),
                            _ => None,
                        },
                        _ => None,
                    };

                    if let Some(secret) = secret {
                        (LEGACY_KEY, secret)
                    } else {
                        return Err(SelectionError {
                            kind: SelectionErrorKind::Unsupported,
                            engine,
                            opt: "--identity",
                        }
                        .into());
                    }
                }
                Channel::Nightly | Channel::Dev => {
                    // I'm not sure if there's an observable difference between nightly/dev and
                    // nightly/dev with a forced nightly identity – I highly doubt it.
                    //
                    // Therefore let's not look for the actual bootstrap keys which would be a
                    // lot of work. Still, we can't just do nothing since we still need to
                    // overwrite any previously set forced stable identity (here we can ignore
                    // the legacy env var which doesn't support that).
                    (KEY, "0")
                }
            }
        }
    };

    cmd.env(key, Some(value));

    Ok(())
}

pub(crate) fn run(
    program: impl AsRef<OsStr>,
    v_opts: &VerbatimOptions<'_>,
    cx: Context<'_>,
) -> io::Result<Result<(), ExitStatusError>> {
    let mut cmd = Command::new(program, cx);
    configure_v_opts(&mut cmd, v_opts);
    cmd.execute().map(|status| status.exit_ok())
}

pub(crate) fn open(path: &Path, cx: Context<'_>) -> io::Result<()> {
    if cx.opts().dbg_opts.verbose {
        debug(|p| {
            write!(p, "running ")?;

            p.with(palette::COMMAND.on_default().bold(), |p| write!(p, "⟨open⟩ "))?;
            p.with(AnsiColor::Green, |p| write!(p, "{}", path.display()))
        })
        .done();
    }

    open::that(path)
}

pub(crate) fn install_latest_main(cx: Context<'_>) -> Result {
    let cmd = Command::new("rustup-toolchain-install-master", cx);
    cmd.execute()?.exit_ok().map_err(io::Error::other)?;
    Ok(())
}

pub(crate) fn install_toolchains(toolchains: Vec<String>, cx: Context<'_>) -> Result {
    let mut cmd = Command::rustup(cx);
    cmd.arg("install");
    cmd.args(toolchains);
    cmd.execute()?.exit_ok().map_err(io::Error::other)?;
    Ok(())
}

pub(crate) fn uninstall_toolchains(toolchains: Vec<String>, cx: Context<'_>) -> Result {
    let mut cmd = Command::rustup(cx);
    cmd.arg("uninstall");
    cmd.args(toolchains);
    cmd.execute()?.exit_ok().map_err(io::Error::other)?;
    Ok(())
}

pub(crate) fn list_toolchains(cx: Context<'_>) -> Result {
    let mut cmd = Command::rustup(cx);
    cmd.arg("toolchain");
    cmd.arg("list");
    cmd.execute()?.exit_ok().map_err(io::Error::other)?;
    Ok(())
}

pub(crate) fn query_active_channel(cx: Context<'_>) -> Result<Option<ActiveChannel>> {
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

#[derive(Debug)]
pub(crate) enum ActiveChannel {
    Stable,
    Beta,
    Nightly,
}

impl fmt::Display for ActiveChannel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Stable => "stable",
            Self::Beta => "beta",
            Self::Nightly => "nightly",
        })
    }
}

impl<'cx> Command<'cx> {
    fn rustup(cx: Context<'cx>) -> Self {
        Self::new("rustup", cx)
    }
}

// FIXME: turn this into a query
pub(crate) fn probe_identity(opts: &Options<'_>) -> Identity {
    // FIXME: This doesn't take into account verbatim env vars (more specifically,
    //        `//@ rustc-env`).
    opts.b_opts.identity.or_else(environment::probe_identity).unwrap_or_default()
}

/// Engine-specific build options.
pub(crate) enum EngineOptions<'a> {
    ClippyDriver,
    Rustc(CompileOptions),
    Rustdoc(DocOptions<'a>),
    Rustfmt,
}

impl EngineOptions<'_> {
    pub(crate) fn engine(&self) -> Engine {
        match self {
            Self::ClippyDriver => Engine::ClippyDriver,
            Self::Rustc(_) => Engine::Rustc,
            Self::Rustdoc(_) => Engine::Rustdoc,
            Self::Rustfmt => Engine::Rustfmt,
        }
    }
}

#[derive(Clone, Copy, SmallKey)]
pub(crate) enum Engine {
    ClippyDriver,
    Rustc,
    Rustdoc,
    Rustfmt,
}

impl Engine {
    pub(crate) const fn name(self) -> &'static str {
        match self {
            Self::ClippyDriver => "clippy-driver",
            Self::Rustc => "rustc",
            Self::Rustdoc => "rustdoc",
            Self::Rustfmt => "rustfmt",
        }
    }

    const fn name_for_version_string(self) -> &'static str {
        match self {
            Self::ClippyDriver => "clippy",
            _ => self.name(),
        }
    }

    const fn logging_env_key(self) -> Option<&'static str> {
        match self {
            // FIXME: Figure out the name of these keys if there're any.
            Self::ClippyDriver | Self::Rustfmt => None,
            Self::Rustc => Some("RUSTC_LOG"),
            // FIXME: Shouldn't we *also* set RUSTC_LOG? After all, both can be built from source &
            //        they have two separate logging setups that are both run (right?).
            Self::Rustdoc => Some("RUSTDOC_LOG"),
        }
    }

    fn env_opts(self) -> Option<&'static [String]> {
        match self {
            Self::ClippyDriver => None, // FIXME: Introduce CLIPPY_FLAGS
            Self::Rustc => environment::rustc_options(),
            Self::Rustdoc => environment::rustdoc_options(),
            Self::Rustfmt => None,
        }
    }

    fn path(self, cx: Context<'_>) -> Result<PathBuf, QueryEnginePathError> {
        crate::context::invoke!(cx.query_engine_path(self))
    }

    fn command(
        self,
        cx: Context<'_>,
        add: AddRuntimeLibraryPath,
    ) -> Result<Command<'_>, QueryEnginePathError> {
        let path = self.path(cx)?;
        let mut cmd = Command::new(&path, cx);

        if cfg!(unix) {
            let add = match add {
                AddRuntimeLibraryPath::Yes => true,
                AddRuntimeLibraryPath::IfAncientVersion => {
                    self.version(cx).is_ok_and(|version| match version.channel {
                        Channel::Stable | Channel::Beta { .. } => version.triple < V!(1, 7, 0),
                        Channel::Nightly | Channel::Dev => match version.commit {
                            // NOTE: I couldn't fully verify this since the earliest nightly one can
                            // download (for my platform) is nightly-2016-03-08 at the time of writing.
                            // I presume the following PR made it unnecessary to add the path:
                            // <rust-lang/rust#30739>
                            Some(commit) => commit.date < D!(2016, 01, 08),
                            // Conservative choice; we certainly don't want to error out if we can't
                            // determine it (=1.7.0) since that would be annoying and entirely unnecessary.
                            None => version.triple <= V!(1, 7, 0),
                        },
                    })
                }
            };

            // FIXME: We assume that the path is of the form "$PREFIX/bin/$FILE" and that the corresponding library
            //        folder is "$PREFIX/lib/". This relies on the likely undocumented/unstable file structure of
            //        rustup toolchains.
            if add && let Some(path) = path.ancestors().nth(const { ["bin", "*"].len() }) {
                cmd.env("LD_LIBRARY_PATH", Some(path.join("lib")));
            }
        }

        Ok(cmd)
    }

    pub(crate) fn version(
        self,
        cx: Context<'_>,
    ) -> Result<Version<String>, QueryEngineVersionError> {
        // For now for simplicity we're just gonna use the version of the "corresponding" rustc for
        // engines that use a "wildly different" versioning system since I don't feel like digging
        // deeper into this matter & updating all version-dependent lowerings to account for every
        // custom scheme. Using rustc's version should be good enough for the time being.
        let engine = match self {
            // For context, the version triple seems to be rustc's but shifted one to the right and
            // zero-extended (so, 1.97.1 => 0.1.97).
            Self::ClippyDriver => Self::Rustc,
            Self::Rustfmt => Self::Rustc,
            _ => self,
        };

        engine.real_version(cx)
    }

    pub(crate) fn real_version(
        self,
        cx: Context<'_>,
    ) -> Result<Version<String>, QueryEngineVersionError> {
        crate::context::invoke!(cx.query_engine_version(self))
    }
}

enum AddRuntimeLibraryPath {
    Yes,
    IfAncientVersion,
}

mod palette {
    use anstyle::AnsiColor;

    pub(super) const VARIABLE: AnsiColor = AnsiColor::Yellow;
    pub(super) const COMMAND: AnsiColor = AnsiColor::Magenta;
    pub(super) const ARGUMENT: AnsiColor = AnsiColor::Green;
}

#[derive_const(Default)]
#[derive(Clone)] // FIXME: awful
pub(crate) struct CompileOptions {
    pub(crate) fragment: FragmentKind,
    pub(crate) check_only: bool,
    pub(crate) shallowness: Option<Shallowness>,
    pub(crate) dump: Option<Ir>,
}

#[derive_const(Default)]
#[derive(Clone, Copy)]
pub(crate) enum FragmentKind {
    #[default]
    File,
    Expr,
}

#[derive(Clone, Copy)]
pub(crate) enum Shallowness {
    ParseOnly,
    CfgFalse,
}

#[derive(Clone, Copy)]
pub(crate) enum Ir {
    Ast,
    Astpp,
    Xast,
    Xastpp,
    Hir,
    Hirpp,
    Thir,
    Mir,
    Lir,
    Asm,
}

#[allow(clippy::struct_excessive_bools)] // not worth to address
pub(crate) struct DocOptions<'a> {
    pub(crate) backend: DocBackend,
    pub(crate) crate_version: Option<String>,
    pub(crate) private: bool,
    pub(crate) hidden: bool,
    pub(crate) layout: bool,
    pub(crate) link_to_def: bool,
    pub(crate) normalize: bool,
    pub(crate) theme: Option<Theme>,
    pub(crate) v_opts: VerbatimOptions<'a, ()>,
}

#[derive(Clone)]
pub(crate) enum Theme {
    Default,
    Fixed(String),
}

#[derive(Clone, Default)] // FIXME: `Clone` is awful!
#[allow(clippy::struct_excessive_bools)] // not worth to address
pub(crate) struct BuildOptions {
    pub(crate) cfgs: Vec<String>,
    pub(crate) unstable_features: Vec<Feature>,
    pub(crate) extern_crates: Vec<String>,
    pub(crate) suppress_lints: bool,
    pub(crate) internals: bool,
    pub(crate) identity: Option<Identity>,
    pub(crate) no_dedupe: bool,
    pub(crate) log: Option<String>,
    pub(crate) no_backtrace: bool,
}

#[derive(Clone)]
pub(crate) struct Feature {
    pub(crate) feat_or_feat_shorthand: String,
}

#[derive(Clone, Copy)]
pub(crate) struct DebugOptions {
    pub(crate) verbose: bool,
}

#[derive(Clone, Default)] // FIXME: `Clone` is awful!
pub(crate) struct Options<'a> {
    pub(crate) b_opts: BuildOptions,
    pub(crate) v_opts: VerbatimOptions<'a>,
}

/// Program arguments and environment variables to be passed verbatim.
#[derive(Clone, Default)]
#[cfg_attr(test, derive(PartialEq, Eq, Debug))]
pub(crate) struct VerbatimOptions<'a, V: Append = Vec<(&'a str, Option<&'a str>)>> {
    /// Program arguments to be passed verbatim.
    pub(crate) arguments: Vec<&'a str>,
    /// Environment variables to be passed verbatim.
    pub(crate) variables: V,
}

impl<'a, V: Append> VerbatimOptions<'a, V> {
    pub(crate) fn extend(&mut self, mut other: VerbatimOptions<'a, V>) {
        self.arguments.append(&mut other.arguments);
        self.variables.append(&mut other.variables);
    }
}

pub(crate) trait Append {
    fn append(&mut self, other: &mut Self);
}

impl<T> Append for Vec<T> {
    fn append(&mut self, other: &mut Self) {
        self.append(other);
    }
}

impl Append for () {
    fn append(&mut self, (): &mut Self) {}
}

/// Whether to imply `-Zunstable-options` (for developer convenience).
#[derive(Clone, Copy)]
pub(crate) enum ImplyUnstableOptions {
    Yes,
    No,
}

trait TruncateExt {
    fn truncate_ascii_end(&mut self);
}

impl TruncateExt for Vec<u8> {
    fn truncate_ascii_end(&mut self) {
        self.truncate(self.trim_ascii_end().len());
    }
}

struct Candidate<K> {
    key: K,
    version: Option<VersionTriple>,
    date: Option<Date>,
    stable: bool,
}

fn select_by_version<K: Copy>(
    candidates: &[Candidate<K>],
    engine: Engine,
    opt: &'static str,
    opts: &Options<'_>,
    cx: Context<'_>,
) -> Result<Result<K, SelectionError>> {
    let version = version_for_opt(engine, opt, cx)?;

    let result = 'select: {
        for candidate in candidates {
            match version.channel {
                Channel::Stable | Channel::Beta { .. } => {
                    if Some(version.triple) >= candidate.version {
                        break 'select if !candidate.stable
                            && probe_identity(opts) != Identity::Nightly
                        {
                            Err(SelectionErrorKind::Unstable)
                        } else {
                            Ok(candidate.key)
                        };
                    }
                }
                Channel::Nightly | Channel::Dev => {
                    break 'select match &version.commit {
                        Some(commit) if Some(commit.date) >= candidate.date => Ok(candidate.key),
                        Some(_) => continue,
                        None => match Some(version.triple).cmp(&candidate.version) {
                            Ordering::Greater => Ok(candidate.key),
                            Ordering::Equal => Err(SelectionErrorKind::Ambiguity),
                            Ordering::Less => continue,
                        },
                    };
                }
            }
        }

        Err(SelectionErrorKind::Unsupported)
    };

    Ok(result.map_err(|kind| SelectionError { kind, engine, opt }))
}

fn version_for_opt(engine: Engine, opt: &str, cx: Context<'_>) -> Result<Version<String>> {
    let error = match engine.version(cx) {
        Ok(version) => return Ok(version),
        Err(error) => error,
    };

    Err(self::error(fmt!("failed to retrieve the version of the underyling `{}`", engine.name()))
        // FIXME: Don't use the short description, use the proper one once we have one
        .note(fmt!("caused by: {}", error.short_desc()))
        .note(fmt!("required in order to correctly forward the option `{opt}`"))
        .done()
        .into())
}

struct SelectionError {
    kind: SelectionErrorKind,
    engine: Engine,
    opt: &'static str,
}

impl From<SelectionError> for crate::error::Error {
    fn from(error: SelectionError) -> Self {
        error.emit().into()
    }
}

enum SelectionErrorKind {
    Unsupported,
    Unstable,
    Ambiguity,
}

impl SelectionError {
    // FIXME: Improve the wording of these error messages.
    fn emit(self) -> EmittedError {
        let engine = self.engine.name();

        match self.kind {
            SelectionErrorKind::Unsupported | SelectionErrorKind::Unstable => {
                let unstable = matches!(self.kind, SelectionErrorKind::Unstable);

                let stably = if unstable { "stably " } else { "" };
                let error = error(fmt!(
                    "option `{}` is not {stably}supported with this version of `{engine}`",
                    self.opt
                ));
                let error = if unstable {
                    error.help(fmt!("consider forcing a nightly identity if possible"))
                } else {
                    error
                };
                error.done()
            }
            SelectionErrorKind::Ambiguity => {
                // FIXME: give more information
                let error = error(fmt!(
                    "could not determine how to forward option `{}` to the underlying {engine}",
                    self.opt
                ));
                error.done()
            }
        }
    }
}

fn transform_source<'a>(source: &'a str, e_opts: &EngineOptions<'_>) -> Cow<'a, str> {
    if let EngineOptions::Rustc(CompileOptions { fragment: FragmentKind::Expr, .. }) = e_opts {
        return format!("fn main() {{ println!(\"{{:?}}\", {{\n{source}\n}}) }}").into();
    }

    source.into()
}

// Helpful resources for working with older versions:
// * <https://static.rust-lang.org/manifests.txt>
// * <https://forge.rust-lang.org/infra/archive-stable-version-installers.html>
