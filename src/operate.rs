//! High-level build operations.
//!
//! The low-level build routines are defined in [`crate::build`].

use crate::{
    build::{
        self, CompileOptions, DocOptions, Engine, EngineOptions, ImplyUnstableOptions, Options,
        VerbatimOptions,
    },
    context::Context,
    data::{Crate, CrateName, CrateType, DocBackend, Edition, ExtEdition},
    diagnostic::{error, fmt, warn},
    directive::{self, Revision},
    error::Result,
    source::{SourcePath, SourcePathBuf, Spanned},
    utility::{OsStrExt as _, paint::Painter},
};
use anstyle::AnsiColor;
pub(crate) use manage::Mode as ManagementMode;
use std::{
    ascii::Char,
    cell::LazyCell,
    default::Default::default,
    io::{self, Write as _},
    mem,
    path::{Path, PathBuf},
};

mod manage;

pub(crate) fn perform(
    op: Operation,
    krate: Crate<'_, ExtEdition<'_>>,
    mut opts: Options<'_>,
    deps: Vec<SourcePathBuf>,
    cx: Context<'_>,
) -> Result {
    let mut reads_from_stdin = false;

    // FIXME: We currently also reject `printf '…' | rrc -: '…' -x-` since we 'desugar'
    //        `-:` to SourcePath::Stdin despite being totally reasonable: We clearly
    //        have to distinct sources, STDIN and the one provided inline.
    for path in deps.iter().map(SourcePathBuf::as_ref).chain(krate.path) {
        if let SourcePath::Stdin = path
            && mem::replace(&mut reads_from_stdin, true)
        {
            let error =
                error(fmt!("cannot provide the source code of multiple crates via STDIN")).done();
            return Err(error.into());
        }
    }

    if let Operation::QueryEngineVersion(engine) = op {
        return render_engine_version(engine, &opts, cx);
    }

    compile_deps(deps, &mut opts.b_opts.extern_crates, cx)?;

    match op {
        Operation::Clippy { mode } => clippy(mode, krate, opts, cx),
        Operation::Compile { mode, run, options: c_opts } => {
            compile(mode, run, krate, opts, c_opts, cx)
        }
        Operation::Document { mode, open, options: d_opts } => {
            document(mode, open, krate, opts, d_opts, cx)
        }
        Operation::Format => format(krate, opts, cx),
        Operation::QueryEngineVersion(_) => Ok(()),
        Operation::Manage { mode } => manage::perform(mode, cx),
    }
}

fn compile_deps(deps: Vec<SourcePathBuf>, registry: &mut Vec<String>, cx: Context<'_>) -> Result {
    // This is really primitive. In the future we could introduce `-G, --build-graph <GRAPH>`
    // where the build graph is described via a super concise DSL as originally described in
    // <https://github.com/fmease/rruxwry/issues/3#issuecomment-2619062193>.
    //
    // FIXME: Extend the CLI to support passing arbitrary rrx arguments for individual extern crates.

    registry.reserve(deps.len());
    for path in deps {
        let krate = Crate {
            path: Some(path.as_ref()),
            name: None,
            typ: Some(CrateType::Lib),
            edition: None,
        };
        // FIXME: `build_directive_driven` under `-@`! Don't forget to set Role to Auxiliary!
        //        I guess we want to fwd the active revision (that's what we do for normal
        //        auxiliaries IIRC)?
        build_default(&EngineOptions::Rustc(default()), krate, default(), cx)?;
        // FIXME: unwrap
        let name = CrateName::parse_source_file_relaxed(path.as_ref()).unwrap();
        registry.push(name.into_inner());
    }

    Ok(())
}

fn clippy(
    mode: CompilationMode,
    krate: Crate<'_, ExtEdition<'_>>,
    opts: Options<'_>,
    cx: Context<'_>,
) -> Result {
    const E_OPTS: EngineOptions<'_> = EngineOptions::ClippyDriver;
    match mode {
        CompilationMode::Default => {
            let typ = krate.typ.or(Some(CrateType::Lib));
            let krate = Crate { typ, ..krate };
            build_default(&E_OPTS, krate, opts, cx)?;
        }
        CompilationMode::DirectiveDriven(dir_opts) => {
            build_directive_driven(E_OPTS, krate, dir_opts, opts, cx)?;
        }
    }
    Ok(())
}

fn compile<'a>(
    mode: CompilationMode,
    run: Run,
    krate: Crate<'a, ExtEdition<'a>>,
    opts: Options<'a>,
    c_opts: CompileOptions,
    cx: Context<'a>,
) -> Result {
    let e_opts = EngineOptions::Rustc(c_opts.clone()); // FIXME: clone
    let (krate, opts, run_v_opts) = match mode {
        CompilationMode::Default => {
            let typ = krate.typ.or_else(|| matches!(run, Run::No).then_some(CrateType::Lib));
            let krate = Crate { typ, ..krate };
            let (krate, opts) = build_default(&e_opts, krate, opts, cx)?;
            (krate, opts, default())
        }
        CompilationMode::DirectiveDriven(dir_opts) => {
            build_directive_driven(e_opts, krate, dir_opts, opts, cx)?
        }
    };
    match run {
        Run::Yes => self::run(krate, opts, c_opts, run_v_opts, cx),
        Run::No => Ok(()),
    }
}

fn run(
    krate: Crate<'_>,
    opts: Options<'_>,
    c_opts: CompileOptions,
    run_v_opts: VerbatimOptions<'_>,
    cx: Context<'_>,
) -> Result {
    let crate_name = build::query_crate_name(krate, &opts, c_opts, cx).map_err(|error| {
        // FIXME: Actually create a 'parent' error diagnostic with a message akin to
        //        "failed to run the built binary (requested …)" and smh.
        //        'tuck' the QueryCrateNameError below it (i.e., more indented).
        error.emit()
    })?;

    let path = if let Some(path) = krate.path
        && let Ok(Some(path)) = CrateName::prepare_source_path(path)
        && CrateName::parse_relaxed(Some(path))
            .is_ok_and(|name| name.as_ref() == crate_name.as_ref())
    {
        path
    } else {
        crate_name.as_str()
    };

    let mut path = PathBuf::from_iter([".", path]);
    path.set_extension(std::env::consts::EXE_EXTENSION);

    build::run(&path, &run_v_opts, cx)
        .map_err(|error| {
            self::error(fmt!("failed to run the built binary `{}`", path.display()))
                .note(fmt!("{error}"))
                .done()
        })?
        .map_err(|error| {
            self::error(fmt!("process for `{}` exited unsuccessfully", path.display()))
                .note(fmt!("{}", error.into_status()))
                .done()
        })?;
    Ok(())
}

fn document<'a>(
    mode: DocumentationMode,
    open: Open,
    krate: Crate<'a, ExtEdition<'a>>,
    opts: Options<'a>,
    d_opts: DocOptions<'a>,
    cx: Context<'a>,
) -> Result {
    let (krate, opts) = match mode {
        DocumentationMode::Default => {
            build_default(&EngineOptions::Rustdoc(d_opts), krate, opts, cx)?
        }
        DocumentationMode::CrossCrate => {
            return document_cross_crate(krate, opts, d_opts, open, cx);
        }
        DocumentationMode::DirectiveDriven(dir_opts) => {
            let (krate, opts, _) =
                build_directive_driven(EngineOptions::Rustdoc(d_opts), krate, dir_opts, opts, cx)?;
            (krate, opts)
        }
    };
    match open {
        Open::Yes => self::open(krate, &opts, cx),
        Open::No => Ok(()),
    }
}

fn format(krate: Crate<'_, ExtEdition<'_>>, opts: Options<'_>, cx: Context<'_>) -> Result {
    if let Some(SourcePath::Stdin) = krate.path {
        return Err(error(fmt!("rustfmt doesn't support passing source code via STDIN"))
            .done()
            .into());
    }

    const E_OPTS: EngineOptions<'_> = EngineOptions::Rustfmt;
    let edition = krate.edition.unwrap_or(ExtEdition::LatestStable).resolve(E_OPTS.engine(), cx);
    let krate = Crate { edition, ..krate };
    build::perform(&E_OPTS, krate, &opts, ImplyUnstableOptions::No, cx)
}

fn open(krate: Crate<'_>, opts: &Options<'_>, cx: Context<'_>) -> Result {
    let Some(path) = krate.path else { return Ok(()) };

    let mut artifact_path = PathBuf::from("./doc");

    if let SourcePath::Regular(path) = path
        && let Some(ext) = path.extension()
        && (ext == "md" || ext == "markdown")
    {
        artifact_path.push(path.with_extension("html").file_name().unwrap());
    } else {
        let crate_name = build::query_crate_name(krate, opts, default(), cx).map_err(|error| {
            // FIXME: Actually create a 'parent' error diagnostic with a message akin to
            //        "failed to open the generated docs (requested …)" and smh.
            //        'tuck' the QueryCrateNameError below it (i.e., more indented).
            error.emit()
        })?;

        artifact_path.push(crate_name.as_str());
        artifact_path.push("index.html");
    }

    build::open(&artifact_path, cx).map_err(|error| {
        self::error(fmt!("failed to open the generated docs in a browser"))
            .note(fmt!("{error}"))
            .done()
    })?;
    Ok(())
}

fn document_cross_crate(
    krate: Crate<'_, ExtEdition<'_>>,
    mut opts: Options<'_>,
    d_opts: DocOptions<'_>,
    open: Open,
    cx: Context<'_>,
) -> Result {
    let path = krate.path.ok_or_else(|| {
        error(fmt!(
            "the `PATH` argument was not provided but it's required under `-X`, `--cross-crate`"
        ))
        .done()
    })?;

    let krate = Crate { typ: krate.typ.or(Some(CrateType::Lib)), ..krate };
    // FIXME: The clone is awful!
    let (krate, _) = build_default(&EngineOptions::Rustc(default()), krate, opts.clone(), cx)?;

    let crate_name = build::query_crate_name(krate, &opts, default(), cx).map_err(|error| {
        // FIXME: Actually create a 'parent' error diagnostic with a message akin to
        //        "failed to XYZ (requested …)" and smh.
        //        'tuck' the QueryCrateNameError below it (i.e., more indented).
        error.emit()
    })?;

    let root_crate_name = CrateName::new_unchecked(format!("u_{crate_name}"));
    let root_crate_path = match path {
        SourcePath::Regular(path) => path,
        SourcePath::Stdin => Path::new(""),
    }
    .with_file_name(root_crate_name.as_str())
    .with_extension("rs");

    if !root_crate_path.exists() {
        // While we could omit the `extern crate` declaration in `edition >= Edition::Edition2018`,
        // we would need to recreate the file on each rerun if the edition was 2015 instead of
        // skipping that step since we wouldn't know whether the existing file if applicable was
        // created for a newer edition or not.
        //
        // Moreover keeping this file enables users to modify it after the fact without the fear
        // of it getting overwritten during the next run.
        std::fs::write(
            &root_crate_path,
            format!("extern crate {crate_name}; pub use {crate_name}::*;\n"),
        )?;
    }

    // FIXME: Don't to_owned, extern_crates should be a Cow
    opts.b_opts.extern_crates.push(crate_name.as_str().to_owned());

    let krate = Crate {
        path: Some(SourcePath::Regular(&root_crate_path)),
        name: Some(root_crate_name.as_ref()),
        typ: None,
        ..krate
    };

    build::perform(&EngineOptions::Rustdoc(d_opts), krate, &opts, ImplyUnstableOptions::Yes, cx)?;

    // FIXME: Move this out of this function into the caller `document` to further simplify things
    match open {
        Open::Yes => self::open(krate, &opts, cx),
        Open::No => Ok(()),
    }
}

fn build_default<'a>(
    e_opts: &EngineOptions<'_>,
    krate: Crate<'a, ExtEdition<'a>>,
    mut opts: Options<'a>,
    cx: Context<'_>,
) -> Result<(Crate<'a>, Options<'a>)> {
    // FIXME: Only querying the lastest stable edition of this (the primary) engine
    //        might not be correct for engine==rustdoc since Op::Doc may invoke
    //        rustc too and since here are nightly (& stable?) releases where rustc
    //        and rustdoc differ wrt. to their stable edition IINM.
    //
    //        Figure out if there are such releases and if so how to best address it.
    let edition = krate.edition.unwrap_or(ExtEdition::LatestStable).resolve(e_opts.engine(), cx);
    let krate = Crate { edition, ..krate };
    populate_extern_prelude(krate.typ, &mut opts.b_opts.extern_crates);
    build::perform(e_opts, krate, &opts, ImplyUnstableOptions::Yes, cx)?;
    Ok((krate, opts))
}

fn build_directive_driven<'a>(
    mut e_opts: EngineOptions<'a>,
    krate: Crate<'a, ExtEdition<'a>>,
    mut dir_opts: DirectiveOptions,
    mut opts: Options<'a>,
    cx: Context<'a>,
) -> Result<(Crate<'a>, Options<'a>, VerbatimOptions<'a>)> {
    let path = krate.path.ok_or_else(|| {
        error(fmt!(
            "the `PATH` argument was not provided but it's required under `-@`, `--directives`"
        ))
        .done()
    })?;

    let (path, revision_from_path) = if let SourcePath::Regular(path) = path
        && let Some((path, revision)) = path.as_os_str().rsplit_once(Char::NumberSign)
    {
        let Some(revision) = revision.to_str() else {
            return Err(error(fmt!(
                "active revision suffix `{}` is not valid UTF-8",
                revision.display()
            ))
            .done()
            .into());
        };
        (SourcePath::Regular(Path::new(path)), Some(Revision(revision)))
    } else {
        (path, None)
    };

    match (revision_from_path, &dir_opts.revision) {
        (Some(Revision(rev0)), Some(Revision(rev1))) if rev0 == rev1 => {
            warn(fmt!("the active revision `{rev0}` was passed twice"))
                .note(fmt!("once as a path suffix, once via a flag"))
                .done();
        }
        (Some(Revision(rev0)), Some(Revision(rev1))) => {
            return Err(error(fmt!("two conflicting active revisions were passed"))
                .note(fmt!("path suffix `{rev0}` and flag argument `{rev1}` do not match"))
                .done()
                .into());
        }
        (Some(Revision(rev)), None) => dir_opts.revision = Some(Revision(rev.to_owned())),
        (None, _) => {}
    }

    let directives = directive::gather(
        Spanned::sham(path),
        scope(&e_opts),
        directive::Role::Principal,
        dir_opts.flavor,
        dir_opts.revision.as_ref().map(|Revision(rev)| Revision(rev.as_str())),
        cx,
    )?;

    let aux_base_path = LazyCell::new(|| {
        match path {
            // FIXME: unwrap
            SourcePath::Regular(path) => path.parent().unwrap(),
            SourcePath::Stdin => Path::new(""),
        }
        .join("auxiliary")
    });
    let mut extern_crates = Vec::new();

    directives.auxes.iter().try_for_each(|aux| {
        compile_auxiliary(
            aux,
            &aux_base_path,
            &e_opts,
            dir_opts.clone(),
            // FIXME: This awful!
            opts.clone(),
            directives.build_aux_docs,
            cx,
            &mut extern_crates,
        )
    })?;

    if let Some(rev) = dir_opts.revision {
        opts.b_opts.cfgs.push(rev.into_cfg());
    }

    opts.b_opts.extern_crates.append(&mut extern_crates);

    // Note that if `prefer_dylib` was `Yes` compiletest would now add `-Cprefer-dynamic`
    // if this was `Engine::Rustc`. We might need to do that to at some point, tho I'm
    // honestly not sure about all the consequences. Also note that we currently use a
    // crate type of lib instead of dylib for auxiliaries by default.
    _ = directives.prefer_dylib;

    let edition = match krate.edition {
        // If the resolution of the CLI edition fails, we *don't*
        // want to fall back to the directive edition.
        // FIXME: Passing this (the primary) engine to resolve might not be correct
        //        for engine==rustdoc see comment above the other invocation of
        //        `resolve` in this module.
        Some(edition) => edition.resolve(e_opts.engine(), cx),
        None => directives
            .edition
            // FIXME: HACK:
            .map(|edition| Edition::Raw(cx.map().source(edition.start.span).unwrap())),
    };

    let krate = Crate { path: Some(path), edition, ..krate };

    opts.v_opts.extend(directives.v_opts);
    match &mut e_opts {
        EngineOptions::Rustdoc(d_opts) => {
            d_opts.v_opts.extend(directives.v_d_opts);
        }
        // compiletest doesn't feature directives for exclusively
        // passing verbatim flags to these engines
        EngineOptions::ClippyDriver | EngineOptions::Rustc(..) | EngineOptions::Rustfmt => {}
    };

    build::perform(&e_opts, krate, &opts, ImplyUnstableOptions::No, cx)?;
    Ok((krate, opts, directives.run_v_opts))
}

// FIXME: Support nested auxiliaries!
// FIXME: Detect and reject circular/cyclic auxiliaries.
fn compile_auxiliary<'a>(
    &directive::Auxiliary { ref prefix, path, typ }: &directive::Auxiliary<'a>,
    base_path: &Path,
    e_opts: &EngineOptions<'_>,
    dir_opts: DirectiveOptions,
    // FIXME: Do we actually want to pass along *all* of these opts?
    //        Arguably some of them belong to the root crate only (e.g. crate name).
    //        On top of that, the status quo is inconsistent because
    //        we don't honor the edition (which is also just an "option").
    //        Some options should however be inherited: toolchain, cfgs, rev,
    //        debug. Should subset vs. all be a CLI option?
    mut opts: Options<'a>,
    doc: bool,
    cx: Context<'a>,
    parent_extern_crates: &mut Vec<String>,
) -> Result {
    let path = path.map(|path| base_path.join(path));

    let directives = directive::gather(
        path.as_deref().map(SourcePath::Regular),
        scope(e_opts),
        directive::Role::Auxiliary,
        dir_opts.flavor,
        dir_opts.revision.as_ref().map(|Revision(rev)| Revision(rev.as_str())),
        cx,
    )?;

    if let Some(revision) = dir_opts.revision {
        opts.b_opts.cfgs.push(revision.into_cfg());
    }

    let directive::InstantiatedDirectives {
        edition,
        v_opts,
        prefer_dylib,
        // FIXME
        build_aux_docs: _,
        // FIXME
        auxes: _,
        v_d_opts: _,
        run_v_opts: _,
    } = directives;

    opts.v_opts.extend(v_opts);

    // Note that if `prefer_dylib` was `Yes` compiletest would now add `-Cprefer-dynamic`
    // if this was `Engine::Rustc`. Please see note in `build_directive_driven`.

    let krate = Crate {
        path: Some(SourcePath::Regular(&path.bare)),
        name: None,
        typ: prefer_dylib.apply(typ),
        // FIXME: HACK:
        edition: edition.map(|edition| Edition::Raw(cx.map().source(edition.start.span).unwrap())),
    };

    // FIXME: Also register library search paths properly
    if let Some(prefix) = prefix {
        parent_extern_crates.push(prefix.to_string());
    }

    populate_extern_prelude(krate.typ, &mut opts.b_opts.extern_crates);

    build::perform(
        match e_opts {
            // FIXME: Does this actually work as expected wrt. to check-only?
            //        Does this lead to all crates in the dependency graph to
            //        get checked-only and everything working out (linking correctly etc)?
            //        I suspect is doesn't because we need to s%/rlib/rmeta/
            EngineOptions::Rustc(..) => e_opts,
            EngineOptions::ClippyDriver | EngineOptions::Rustdoc(_) | EngineOptions::Rustfmt => {
                const { &EngineOptions::Rustc(default()) }
            }
        },
        krate,
        &opts,
        ImplyUnstableOptions::No,
        cx,
    )?;

    if doc && let EngineOptions::Rustdoc(_) = e_opts {
        build::perform(
            // FIXME: Do we actually want to forward these doc opts from the parent crate??
            e_opts,
            krate,
            &opts,
            ImplyUnstableOptions::No,
            cx,
        )?;
    }

    Ok(())
}

fn scope(e_opts: &EngineOptions<'_>) -> directive::Scope {
    match e_opts {
        // FIXME: The scope for rustfmt should be much smaller (it obv. doesn't even support
        //        opts like `--extern` and `-L`, so auxiliaries can't be a thing!).
        EngineOptions::ClippyDriver | EngineOptions::Rustc(..) | EngineOptions::Rustfmt => {
            directive::Scope::Base
        }
        // FIXME: Do we actually want to treat !`-j` as `rustdoc/` (Scope::HtmlDocCk)
        //        instead of `rustdoc-ui/` ("Scope::Rustdoc")
        EngineOptions::Rustdoc(d_opts) => match d_opts.backend {
            DocBackend::Html => directive::Scope::HtmlDocCk,
            DocBackend::Json => directive::Scope::JsonDocCk,
        },
    }
}

impl directive::PreferDylib {
    fn apply(self, typ: Option<CrateType>) -> Option<CrateType> {
        match (self, typ) {
            (_, typ @ Some(_)) => typ,
            // Compiletest defaults to `dylib` unless the target architecture
            // doesn't support dynamic linking in which case it also uses `lib`.
            // Since we don't have any "infrastructure" in place for checking
            // target architectures, let's fall back to the "safer" option.
            (Self::Yes, None) => Some(CrateType::Lib),
            (Self::No, None) => None,
        }
    }
}

fn populate_extern_prelude(typ: Option<CrateType>, extern_crates: &mut Vec<String>) {
    match typ {
        // For convenience and just like Cargo we add `proc_macro` to the external prelude.
        // FIXME: Don't to_string, use Cow
        Some(CrateType::ProcMacro) => extern_crates.push("proc_macro".to_string()),
        _ => {}
    }
}

fn render_engine_version(engine: Engine, opts: &Options<'_>, cx: Context<'_>) -> Result {
    // FIXME: `-@V` may fail to report fake identities as set via `//@ rustc-env: RUST_BOOTSTRAP=…`.
    //        Should we consider that a bug or "out of scope"? We could theoretically gather
    //        directives under `-@V` to obtain this piece of information.

    // FIXME: Don't create a fresh painter that's semi-expensive!
    //        Use the one from the Context once it has one!
    let mut p = Painter::new(io::stdout().lock(), io::BufWriter::new);

    let engines: &[_] = match engine {
        Engine::Rustc => &[engine],
        Engine::ClippyDriver | Engine::Rustdoc | Engine::Rustfmt => &[engine, Engine::Rustc],
    };

    let padding = engines.iter().map(|engine| engine.name().len()).max().unwrap_or_default();

    for &engine in engines {
        write!(p, "{:>padding$}: ", engine.name())?;
        match engine.real_version(cx) {
            Ok(version) => version.paint(build::probe_identity(opts), &mut p),
            Err(error) => p.with(AnsiColor::Red, |p| write!(p, "[{}]", error.short_desc())),
        }?;
        writeln!(p)?;
    }

    Ok(())
}

impl<S: AsRef<str>> Revision<S> {
    fn into_cfg(self) -> String {
        self.0.as_ref().replace("-", "_")
    }
}

pub(crate) enum Operation {
    Clippy { mode: CompilationMode },
    Compile { mode: CompilationMode, run: Run, options: CompileOptions },
    Document { mode: DocumentationMode, open: Open, options: DocOptions<'static> },
    Format,
    QueryEngineVersion(Engine),
    Manage { mode: ManagementMode },
}

pub(crate) enum CompilationMode {
    Default,
    DirectiveDriven(DirectiveOptions),
}

pub(crate) enum DocumentationMode {
    Default,
    CrossCrate,
    DirectiveDriven(DirectiveOptions),
}

#[derive(Clone)]
pub(crate) struct DirectiveOptions {
    pub(crate) flavor: directive::Flavor,
    pub(crate) revision: Option<Revision<String>>,
    #[expect(dead_code)] // FIXME
    pub(crate) test: Test,
}

#[derive(Clone, Copy)]
pub(crate) enum Test {
    #[expect(dead_code)] // FIXME
    Yes(Bless),
    No,
}

#[derive(Clone, Copy)]
pub(crate) enum Bless {
    Yes,
    No,
}

#[derive(Clone, Copy)]
pub(crate) enum Run {
    Yes,
    No,
}

#[derive(Clone, Copy)]
pub(crate) enum Open {
    Yes,
    No,
}
