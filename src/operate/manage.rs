use crate::command::{self, ActiveChannel};
use crate::context::Context;
use crate::data::Date;
use crate::diagnostic::{error, fmt};
use crate::error::Result;

const MANIFESTS_URL: &str = "http://static.rust-lang.org/manifests.txt";

pub(super) fn perform(mode: Mode, cx: Context<'_>) -> Result {
    match mode {
        Mode::Install { toolchains } => install(toolchains, cx),
        Mode::List => command::list_toolchains(cx),
        Mode::Synchronize => synchronize(cx),
        Mode::Uninstall { toolchains } => command::uninstall_toolchains(toolchains, cx),
    }
}

fn install(mut toolchains: Vec<String>, cx: Context<'_>) -> Result {
    // * assoc CWD with toolchain in $XDG_DATA_HOME/rruxwry/toolchains.toml

    let mut install_latest_main = false;

    toolchains.retain(|toolchain| {
        if toolchain == "main" {
            install_latest_main = true;
            return false;
        }

        true
    });

    if install_latest_main {
        command::install_latest_main(cx)?;
    }

    if !toolchains.is_empty() {
        command::install_rustup_toolchains(toolchains, cx)?;
    }

    Ok(())
}

fn synchronize(cx: Context<'_>) -> Result {
    // FIXME: Traverse upwards to find the manifest.
    //        The `rust-toolchain.toml` file should then be put there.
    if !std::fs::exists("Cargo.toml")? {
        return Err(error(fmt!("failed to find a `Cargo.toml` in the current directory"))
            .note(fmt!("this artificial requirement is a safeguard"))
            .done()
            .into());
    }

    toml::edit(std::path::Path::new("rust-toolchain.toml"), |document| {
        use toml::{FormattedExt as _, ItemExt as _};
        use toml_edit::{Value, table, value};
        // `toml_edit` defaults to an *inline* table in `Item::index_mut(&str)`
        // which we don't want.
        // FIXME: "channel" indexing may panic
        // FIXME: unwrap
        let channel_ = &mut document["toolchain"].defaulting_to(table)["channel"]
            .defaulting_to(|| value(String::new()))
            .as_value_mut()
            .unwrap();
        // FIXME: panic
        let Value::String(string) = channel_ else { panic!() };
        string.update(query_latest_version(cx)?);
        Ok(())
    })?;

    Ok(())
}

// FIXME: start/open+end/close "session" / "scope"
pub(crate) enum Mode {
    Install { toolchains: Vec<String> },
    List,
    Synchronize,
    Uninstall { toolchains: Vec<String> },
}

// FIXME: Log network fetch
fn query_latest_version(cx: Context<'_>) -> Result<String> {
    // FIXME: unwrap
    let channel = command::query::active_channel(cx)?.unwrap();
    let suffix = match channel {
        ActiveChannel::Stable => "/channel-rust-stable.toml",
        ActiveChannel::Beta => "/channel-rust-beta.toml",
        ActiveChannel::Nightly => "/channel-rust-nightly.toml",
    };

    // FIXME: unwraps
    let source = ureq::get(MANIFESTS_URL).call().unwrap().into_body().read_to_string().unwrap();
    let line = source.lines().rev().find_map(|line| line.strip_suffix(suffix)).unwrap();

    let (_, date) = line.rsplit_once('/').unwrap();

    // FIXME: For the beta & stable channel attempt to find the version since that's more conventional.
    //        However, just because the TOML file lists it at key `pkg.rust.version` doesn't mean we
    //        can just pick it: The version has to appear in the manifests.txt for it to be visibile to
    //        `rustup`. E.g., while `beta-2021-02-12` points to `1.51.0-beta.1` we can't resolve to it
    //        because there's no `channel-rust-1.51.0-beta.1.toml`.

    // FIXME: unwrap
    // Sanity check.
    let date = Date::parse(date).unwrap();

    Ok(format!("{channel}-{date}"))
}

mod toml {
    use crate::error::Result;
    use std::fs;
    use toml_edit::{DocumentMut, Formatted, Item};

    pub(super) fn edit(
        path: &std::path::Path,
        edit: impl FnOnce(&mut DocumentMut) -> Result,
    ) -> Result {
        let source = match fs::read_to_string(path) {
            Ok(source) => source,
            Err(error) if let std::io::ErrorKind::NotFound = error.kind() => String::new(),
            Err(error) => return Err(error.into()),
        };
        // FIXME: unwrap
        let mut document = source.parse::<DocumentMut>().unwrap();
        edit(&mut document)?;
        fs::write(path, document.to_string())?;
        Ok(())
    }

    // Sadly, `toml_edit` doesn't provide us with a way to update the value of something formatted
    // while keeping the existing decor. See <https://github.com/toml-rs/toml/issues/231>.
    pub(super) trait FormattedExt<T> {
        fn update(&mut self, value: T);
    }

    // Unfortunately, `toml_edit::repr::ValueRepr` is private, so we can't be generic.
    impl FormattedExt<String> for Formatted<String> {
        fn update(&mut self, value: String) {
            let decor = std::mem::take(self.decor_mut());
            // There is neither a`Formatted::value_mut` nor a `Formatted::new_with_decor`.
            *self = Self::new(value);
            *self.decor_mut() = decor;
        }
    }

    pub(super) trait ItemExt {
        fn defaulting_to(&mut self, default: fn() -> Self) -> &mut Self;
    }

    impl ItemExt for Item {
        fn defaulting_to(&mut self, default: fn() -> Self) -> &mut Self {
            if let Self::None = self {
                *self = default();
            }
            self
        }
    }
}
