//! Ownership and release checks used by both standalone product commands.
//! The only bytes installed are the staged executable that passed build-info.

pub mod channel;
pub mod install;

use std::{
    fs,
    io::Read,
    path::{Path, PathBuf},
};

/// A GitHub repository, as `owner/name`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GithubRepository {
    /// Account or organization that owns the repository.
    pub owner: &'static str,
    /// Repository name.
    pub name: &'static str,
}

/// Package-manager names printed in manual upgrade instructions. `None`
/// means the product is not published through that package manager.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InstallHints {
    /// crates.io package for `cargo install`.
    pub cargo: Option<&'static str>,
    /// npm package for `npm i -g`.
    pub npm: Option<&'static str>,
    /// Homebrew formula for `brew upgrade`.
    pub homebrew: Option<&'static str>,
}

/// One executable published through cargo-dist GitHub releases: where its
/// releases live, how its installer receipt identifies it and how a user
/// upgrades it by hand.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Product {
    /// Cargo-dist application and receipt namespace.
    pub package: &'static str,
    /// Platform-independent command name.
    pub command: &'static str,
    /// Repository whose GitHub releases carry the installers and archives.
    pub repository: GithubRepository,
    /// Repository the cargo-dist install receipt names as its `source`.
    pub receipt_source: GithubRepository,
    /// Packages released from [`Self::repository`] with `<package>-v<version>`
    /// tags. Must include [`Self::package`]. A plain `v<version>` tag is a
    /// release of every listed package.
    pub tag_packages: &'static [&'static str],
    /// Distribution profile the release plan and `build-info` must report,
    /// when the product publishes more than one.
    pub profile: Option<&'static str>,
    /// Command of a product installed side by side that must never be the
    /// same file as this one.
    pub peer_command: Option<&'static str>,
    /// Manual upgrade instructions.
    pub install_hints: InstallHints,
}

const BITROUTER_REPOSITORY: GithubRepository = GithubRepository {
    owner: "bitrouter",
    name: "bitrouter",
};
const BITROUTER_PACKAGES: &[&str] = &["bitrouter", "bitrouter-bro"];

impl Product {
    /// The `bitrouter` gateway service.
    pub const SERVICE: Self = Self {
        package: "bitrouter",
        command: "bitrouter",
        repository: BITROUTER_REPOSITORY,
        receipt_source: BITROUTER_REPOSITORY,
        tag_packages: BITROUTER_PACKAGES,
        profile: Some("full"),
        peer_command: Some("bro"),
        install_hints: InstallHints {
            cargo: Some("bitrouter"),
            npm: Some("bitrouter"),
            homebrew: Some("bitrouter"),
        },
    };

    /// The `bro` agent harness.
    pub const BRO: Self = Self {
        package: "bitrouter-bro",
        command: "bro",
        repository: BITROUTER_REPOSITORY,
        receipt_source: BITROUTER_REPOSITORY,
        tag_packages: BITROUTER_PACKAGES,
        profile: None,
        peer_command: Some("bitrouter"),
        install_hints: InstallHints {
            cargo: Some("bitrouter-bro"),
            npm: Some("bitrouter-bro"),
            homebrew: Some("bitrouter-bro"),
        },
    };

    /// Native executable filename for the current platform.
    pub fn binary(self) -> String {
        format!("{}{}", self.command, std::env::consts::EXE_SUFFIX)
    }
}

/// Identify package managers by the canonical executable location. Cargo-dist
/// also installs into Cargo home, so a matching receipt takes precedence there.
pub fn install_method(exe: &Path, cargo_home: Option<&Path>) -> &'static str {
    let parent = exe.parent();
    if parent
        .and_then(Path::file_name)
        .is_some_and(|n| n == ".bin_real")
        && parent
            .and_then(Path::parent)
            .and_then(Path::file_name)
            .is_some_and(|n| n == "node_modules")
    {
        "npm"
    } else if exe
        .ancestors()
        .any(|p| p.file_name().is_some_and(|n| n == "Cellar"))
    {
        "homebrew"
    } else if cargo_home.is_some_and(|home| {
        let bin = home.join("bin");
        parent == Some(bin.as_path()) || bin.canonicalize().ok().as_deref() == parent
    }) {
        "cargo"
    } else {
        "unknown"
    }
}

/// Resolve the bin directory convention used by cargo install and cargo-dist.
pub fn cargo_home() -> Option<PathBuf> {
    std::env::var_os("CARGO_HOME")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::home_dir().map(|h| h.join(".cargo")))
}

/// Find the combined npm package containing a canonical native executable.
///
/// Requires the packaged layout and the enclosing `bitrouter-bro` manifest.
pub fn paired_npm_root(product: Product, exe: &Path) -> Option<&Path> {
    let native_root = exe.parent()?.parent()?.parent()?;
    let package = if product == Product::BRO {
        native_root
    } else if product == Product::SERVICE && native_root.file_name()? == "core" {
        native_root.parent()?
    } else {
        return None;
    };
    if exe
        != native_root
            .join("node_modules")
            .join(".bin_real")
            .join(product.binary())
    {
        return None;
    }
    combined_manifest(package).map(|_| package)
}

/// Find the combined npm package owning a canonical BitRouter launcher.
///
/// Requires the installed package directory and its exact service bin entry.
pub fn paired_npm_launcher(launcher: &Path) -> Option<&Path> {
    const ENTRY: &str = "core/run-bitrouter.js";
    let package = launcher.parent()?.parent()?;
    if launcher != package.join(ENTRY)
        || package.file_name()? != Product::BRO.package
        || package.parent()?.file_name()? != "node_modules"
    {
        return None;
    }
    let manifest = combined_manifest(package)?;
    (manifest["bin"][Product::SERVICE.command] == ENTRY).then_some(package)
}

fn combined_manifest(package: &Path) -> Option<serde_json::Value> {
    const MAX_MANIFEST: u64 = 128 * 1024;
    let path = package.join("package.json");
    if !path.symlink_metadata().ok()?.is_file() {
        return None;
    }
    let mut bytes = Vec::new();
    fs::File::open(path)
        .ok()?
        .take(MAX_MANIFEST + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() as u64 > MAX_MANIFEST {
        return None;
    }
    let manifest: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    (manifest["name"] == Product::BRO.package).then_some(manifest)
}

/// Product-specific package-manager instructions for an unmanaged executable.
pub fn manual_command(product: Product, method: &str) -> String {
    let hints = product.install_hints;
    let command = match method {
        "cargo" => hints
            .cargo
            .map(|name| format!("cargo install {name} --bin {} --force", product.command)),
        "npm" => hints.npm.map(|name| format!("npm i -g {name}@latest")),
        "homebrew" => hints.homebrew.map(|name| format!("brew upgrade {name}")),
        _ => None,
    };
    command.unwrap_or_else(|| {
        format!(
            "Use the {} installer from a split release matching this platform.",
            product.package
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manual_commands_follow_install_hints() {
        assert_eq!(
            manual_command(Product::BRO, "cargo"),
            "cargo install bitrouter-bro --bin bro --force"
        );
        assert_eq!(
            manual_command(Product::SERVICE, "npm"),
            "npm i -g bitrouter@latest"
        );
        assert_eq!(
            manual_command(Product::SERVICE, "homebrew"),
            "brew upgrade bitrouter"
        );
        let product = Product {
            package: "example",
            command: "example",
            install_hints: InstallHints {
                cargo: None,
                npm: Some("@example/cli"),
                homebrew: Some("example/tap/example"),
            },
            ..Product::SERVICE
        };
        assert_eq!(
            manual_command(product, "cargo"),
            "Use the example installer from a split release matching this platform."
        );
        assert_eq!(
            manual_command(product, "npm"),
            "npm i -g @example/cli@latest"
        );
        assert_eq!(
            manual_command(product, "homebrew"),
            "brew upgrade example/tap/example"
        );
    }

    #[test]
    fn recognizes_only_the_combined_npm_layout() -> anyhow::Result<()> {
        let root = tempfile::tempdir()?;
        let package = root.path().canonicalize()?.join("bitrouter-bro");
        let bro_dir = package.join("node_modules/.bin_real");
        let core_dir = package.join("core/node_modules/.bin_real");
        std::fs::create_dir_all(&bro_dir)?;
        std::fs::create_dir_all(&core_dir)?;
        std::fs::write(package.join("package.json"), r#"{"name":"bitrouter-bro"}"#)?;
        assert_eq!(
            paired_npm_root(Product::BRO, &bro_dir.join(Product::BRO.binary())),
            Some(package.as_path())
        );
        let core = core_dir.join(Product::SERVICE.binary());
        assert_eq!(
            paired_npm_root(Product::SERVICE, &core),
            Some(package.as_path())
        );
        assert!(
            paired_npm_root(Product::SERVICE, &bro_dir.join(Product::SERVICE.binary())).is_none()
        );
        std::fs::write(package.join("package.json"), r#"{"name":"bitrouter"}"#)?;
        assert!(paired_npm_root(Product::SERVICE, &core).is_none());
        Ok(())
    }
}
