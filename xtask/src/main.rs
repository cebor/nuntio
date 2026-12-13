//! Project automation: `cargo xtask <command>`.
//!
//! - `icons`: render `assets/icon.svg` into the PNG/ICO/ICNS icons that are
//!   committed under `assets/icons/`. The ICO is cropped to the rounded
//!   square: Windows icons fill their canvas, macOS and Linux icons keep a
//!   margin.
//! - `package`: build a release and package it for the host platform into
//!   `dist/`: tar.gz, .deb and AppImage on Linux, a universal .app in a .dmg
//!   on macOS, a .zip and an Inno Setup installer on Windows.
//! - `changelog [<range>]`: release notes in Markdown from the `Changelog:`
//!   commit trailers (see CONTRIBUTING.md), e.g. `v0.1.0..HEAD`.
//! - `site [serve]`: generate the website's derived files and build it with
//!   Zola into `site/public/`, or serve it locally with live reload.
//! - `drive <command>`: start nuntio with its debug server and remote-control
//!   it: screenshots, screen text, keys, mouse, frame recordings.

mod args;
mod drive;

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail, ensure};

use crate::args::Args;

const NAME: &str = "nuntio";
/// The config editor and the apps (notes), built from the same package. They
/// must not land on the global PATH: nuntio adds them only inside its panes.
const HELPERS: [&str; 2] = ["nuntio-config", "nuntio-apps"];
/// The dependency license notices shipped in every package.
const THIRD_PARTY: &str = "THIRD-PARTY-LICENSES.html";
const ICO_SIZES: [u32; 7] = [16, 24, 32, 48, 64, 128, 256];
const ICNS_SIZES: [u32; 7] = [16, 32, 64, 128, 256, 512, 1024];
const LINUX_ICON_SIZES: [u32; 7] = [16, 32, 48, 64, 128, 256, 512];
/// AppStream component id, as in `assets/nuntio.metainfo.xml`.
const METAINFO_ID: &str = "io.github.cebor.nuntio";

fn main() -> Result<()> {
    let mut args = Args::new(std::env::args().skip(1));
    let command = args.positional();
    match command.as_deref() {
        Some("icons") => {
            args.finish("icons")?;
            icons()
        }
        Some("package") => {
            args.finish("package")?;
            package()
        }
        Some("site") => {
            let serve = args.flag("serve");
            args.finish("site")?;
            site(serve)
        }
        Some("drive") => drive::main(args),
        Some("changelog") => {
            let range = args.positional();
            args.finish("changelog")?;
            print!("{}", changelog(range.as_deref().unwrap_or("HEAD"))?);
            Ok(())
        }
        _ => {
            eprintln!(
                "usage: cargo xtask <icons|package|changelog [<range>]|site [serve]|drive <command>>"
            );
            std::process::exit(2);
        }
    }
}

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("xtask lives in the workspace root")
        .to_owned()
}

fn run(command: &mut Command) -> Result<()> {
    eprintln!("$ {command:?}");
    let status = command
        .status()
        .with_context(|| format!("failed to run {:?}", command.get_program()))?;
    ensure!(
        status.success(),
        "{:?} failed with {status}",
        command.get_program()
    );
    Ok(())
}

/// Where a program is on the `PATH`.
fn on_path(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|dir| dir.join(name))
        .find(|candidate| candidate.is_file())
}

/// Whether `program` runs and answers `--version`.
fn available(program: &str) -> bool {
    Command::new(program)
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success())
}

fn version() -> Result<String> {
    let manifest = fs::read_to_string(root().join("Cargo.toml"))?;
    manifest
        .lines()
        .find_map(|line| line.strip_prefix("version = \""))
        .and_then(|rest| rest.strip_suffix('"'))
        .map(str::to_owned)
        .context("no workspace version in Cargo.toml")
}

/// The version packages are built as: `NUNTIO_VERSION` for dev builds (set
/// by CI, like `1.2.3-dev.4`), else Cargo.toml's. The nuntio binary reads
/// the same variable at compile time.
fn package_version() -> Result<String> {
    match std::env::var("NUNTIO_VERSION") {
        Ok(v) if !v.is_empty() => {
            ensure!(
                is_dev_version(&v),
                "NUNTIO_VERSION must look like 1.2.3-dev.4, not {v}"
            );
            Ok(v)
        }
        _ => version(),
    }
}

/// `X.Y.Z-dev.N` with four numbers.
fn is_dev_version(v: &str) -> bool {
    v.split_once("-dev.").is_some_and(|(core, n)| {
        let parts: Vec<&str> = core.split('.').collect();
        parts.len() == 3 && parts.iter().chain([&n]).all(|p| p.parse::<u64>().is_ok())
    })
}

/// The version without pre-release or build suffix, for metadata that must
/// be numeric (Info.plist, the installer's file version).
fn numeric_version(v: &str) -> &str {
    v.split(['-', '+']).next().unwrap_or(v)
}

/// The Debian package version: `~` sorts a dev build before its release.
fn deb_version(v: &str) -> String {
    format!("{}-1", v.replacen("-dev.", "~dev.", 1))
}

/// Debian's name for a Rust target architecture.
fn deb_arch(arch: &str) -> &str {
    match arch {
        "x86_64" => "amd64",
        "aarch64" => "arm64",
        other => other,
    }
}

// ------------------------------------------------------------ changelog

/// Categories of the `Changelog:` trailer and their headings, in order.
const CHANGELOG_KINDS: [(&str, &str); 7] = [
    ("added", "Added"),
    ("changed", "Changed"),
    ("deprecated", "Deprecated"),
    ("removed", "Removed"),
    ("fixed", "Fixed"),
    ("security", "Security"),
    ("performance", "Performance"),
];

fn changelog(range: &str) -> Result<String> {
    let output = Command::new("git")
        .current_dir(root())
        .args([
            "log",
            "--reverse",
            "--format=%(trailers:key=Changelog,valueonly,separator=)%x09%s",
            range,
        ])
        .output()
        .context("failed to run git")?;
    ensure!(
        output.status.success(),
        "git log failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(format_changelog(&String::from_utf8(output.stdout)?))
}

/// Group `kind<TAB>subject` lines into Markdown sections.
fn format_changelog(log: &str) -> String {
    let entries: Vec<(String, &str)> = log
        .lines()
        .filter_map(|line| line.split_once('\t'))
        .filter(|(kind, _)| !kind.trim().is_empty())
        .map(|(kind, subject)| (kind.trim().to_lowercase(), subject))
        .collect();
    let mut out = String::new();
    for (kind, heading) in CHANGELOG_KINDS {
        let items: Vec<&str> = entries
            .iter()
            .filter(|(k, _)| k == kind)
            .map(|(_, subject)| *subject)
            .collect();
        if items.is_empty() {
            continue;
        }
        out += &format!("### {heading}\n\n");
        for item in items {
            out += &format!("- {item}\n");
        }
        out += "\n";
    }
    let unknown: Vec<&str> = entries
        .iter()
        .filter(|(k, _)| !CHANGELOG_KINDS.iter().any(|(kind, _)| kind == k))
        .map(|(k, _)| k.as_str())
        .collect();
    if !unknown.is_empty() {
        eprintln!(
            "warning: unknown changelog categories: {}",
            unknown.join(", ")
        );
    }
    out
}

// ----------------------------------------------------------------- site

fn site(serve: bool) -> Result<()> {
    let root = root();
    let site = root.join("site");
    let config = fs::read_to_string(root.join("docs/config.md"))?;
    fs::write(
        site.join("content/docs/config.md"),
        site_config_page(&config)?,
    )?;
    let privacy = fs::read_to_string(root.join("PRIVACY.md"))?;
    fs::write(
        site.join("content/privacy.md"),
        site_plain_page(
            "PRIVACY.md",
            &privacy,
            "Privacy policy",
            "nuntio collects no data. What the app and the website do and don't do.",
        )?,
    )?;
    copy(&root.join("assets/icon.svg"), &site.join("static/icon.svg"))?;
    copy(
        &root.join("assets/icons/png/32.png"),
        &site.join("static/favicon.png"),
    )?;
    // The hero shot is also the social preview image; the others are used
    // by the configuration reference.
    let screenshots = site.join("static/screenshots");
    copy(
        &root.join("assets/screenshot.png"),
        &screenshots.join("screenshot.png"),
    )?;
    for entry in fs::read_dir(root.join("assets/screenshots"))? {
        let path = entry?.path();
        copy(
            &path,
            &screenshots.join(path.file_name().context("no file name")?),
        )?;
    }

    ensure!(
        available("zola"),
        "zola not found on PATH, see https://www.getzola.org/documentation/getting-started/installation/"
    );
    run(Command::new("zola")
        .current_dir(&site)
        .arg(if serve { "serve" } else { "build" }))
}

/// Turn `docs/config.md` into a Zola page: front matter instead of the H1,
/// and links into the repo pointed at the site's own pages. Screenshots are
/// served from `static/screenshots/`; the page lives at `docs/config/`.
fn site_config_page(markdown: &str) -> Result<String> {
    let body = markdown
        .strip_prefix("# Configuration reference\n")
        .context("docs/config.md must start with `# Configuration reference`")?;
    let body = body.replace(
        "](../README.md#keyboard-shortcuts)",
        "](@/docs/getting-started.md#keyboard-shortcuts)",
    );
    const SCREENSHOTS: &str = "](../assets/screenshots/";
    ensure!(
        body.match_indices("](../")
            .all(|(i, _)| body[i..].starts_with(SCREENSHOTS)),
        "docs/config.md links to a repo file the site doesn't have"
    );
    let body = body.replace(SCREENSHOTS, "](../../screenshots/");
    Ok(format!(
        "+++\ntitle = \"Configuration reference\"\ndescription = \"Every nuntio setting with its default, themes, keybindings and the nuntio-config editor.\"\nweight = 2\n+++\n{body}"
    ))
}

/// Turn a policy file from the repo root (`PRIVACY.md`) into
/// a Zola page, linked from the footer.
fn site_plain_page(file: &str, markdown: &str, title: &str, description: &str) -> Result<String> {
    let body = markdown
        .strip_prefix(&format!("# {title}\n"))
        .with_context(|| format!("{file} must start with `# {title}`"))?;
    ensure!(
        body.match_indices("](")
            .all(|(i, _)| body[i + 2..].starts_with("https://")),
        "{file} may only link to absolute URLs"
    );
    Ok(format!(
        "+++\ntitle = \"{title}\"\ndescription = \"{description}\"\ntemplate = \"plain.html\"\n+++\n{body}"
    ))
}

// ---------------------------------------------------------------- icons

/// Render the SVG region `area` (in SVG user units) onto a `size`×`size`
/// pixmap as straight (non-premultiplied) RGBA.
fn render_rgba(
    tree: &resvg::usvg::Tree,
    size: u32,
    area: resvg::tiny_skia::Rect,
) -> Result<Vec<u8>> {
    let mut pixmap = resvg::tiny_skia::Pixmap::new(size, size).context("pixmap")?;
    let scale = size as f32 / area.width();
    resvg::render(
        tree,
        resvg::tiny_skia::Transform::from_scale(scale, scale)
            .pre_translate(-area.left(), -area.top()),
        &mut pixmap.as_mut(),
    );
    Ok(pixmap
        .pixels()
        .iter()
        .flat_map(|p| {
            let c = p.demultiply();
            [c.red(), c.green(), c.blue(), c.alpha()]
        })
        .collect())
}

/// The sizes of the committed PNGs: every size one of the icon formats uses.
fn png_sizes() -> BTreeSet<u32> {
    [ICO_SIZES.as_slice(), &ICNS_SIZES, &LINUX_ICON_SIZES]
        .into_iter()
        .flatten()
        .copied()
        .collect()
}

fn icons() -> Result<()> {
    let assets = root().join("assets");
    let svg = fs::read(assets.join("icon.svg"))?;
    let tree = resvg::usvg::Tree::from_data(
        &svg,
        &resvg::usvg::Options::default(),
        &resvg::usvg::Resolvers::default(),
    )?;
    let full =
        resvg::tiny_skia::Rect::from_xywh(0.0, 0.0, tree.size().width(), tree.size().height())
            .context("svg size")?;
    // The rounded square including its outline stroke.
    let artwork = tree
        .root()
        .abs_stroke_bounding_box()
        .context("icon artwork is empty")?;
    ensure!(
        (artwork.width() - artwork.height()).abs() < 0.5,
        "icon artwork must be square, is {}×{}",
        artwork.width(),
        artwork.height()
    );
    let out = assets.join("icons");
    fs::create_dir_all(out.join("png"))?;

    let mut ico = ico::IconDir::new(ico::ResourceType::Icon);
    let mut icns = icns::IconFamily::new();
    for size in png_sizes() {
        let rgba = render_rgba(&tree, size, full)?;
        let image = ico::IconImage::from_rgba_data(size, size, rgba.clone());
        image.write_png(fs::File::create(out.join(format!("png/{size}.png")))?)?;
        if ICO_SIZES.contains(&size) {
            // Windows icons fill their whole canvas, so the ICO is cropped
            // to the artwork instead of keeping the margin.
            let cropped = render_rgba(&tree, size, artwork)?;
            let cropped = ico::IconImage::from_rgba_data(size, size, cropped);
            ico.add_entry(ico::IconDirEntry::encode(&cropped)?);
        }
        if ICNS_SIZES.contains(&size) {
            let image = icns::Image::from_data(icns::PixelFormat::RGBA, size, size, rgba)?;
            icns.add_icon(&image)?;
        }
    }
    ico.write(fs::File::create(out.join(format!("{NAME}.ico")))?)?;
    icns.write(fs::File::create(out.join(format!("{NAME}.icns")))?)?;
    eprintln!("icons written to {}", out.display());
    Ok(())
}

// -------------------------------------------------------------- package

/// The helper `name` next to the built `nuntio`.
fn helper_of(binary: &Path, name: &str) -> PathBuf {
    binary.with_file_name(format!("{name}{}", std::env::consts::EXE_SUFFIX))
}

/// Builds all binaries of the package; returns the path of `nuntio`.
fn cargo_build(target: Option<&str>) -> Result<PathBuf> {
    let mut command = Command::new(env!("CARGO"));
    command
        .current_dir(root())
        .args(["build", "--release", "--locked", "-p", NAME])
        // Tells the update check that this is a release, not a checkout.
        .env("NUNTIO_BUILD", "release");
    if let Some(target) = target {
        command.args(["--target", target]);
    }
    run(&mut command)?;
    let mut dir = root().join("target");
    if let Some(target) = target {
        dir.push(target);
    }
    Ok(dir
        .join("release")
        .join(format!("{NAME}{}", std::env::consts::EXE_SUFFIX)))
}

fn fresh_dir(path: &Path) -> Result<()> {
    if path.exists() {
        fs::remove_dir_all(path)?;
    }
    fs::create_dir_all(path)?;
    Ok(())
}

fn copy(from: &Path, to: &Path) -> Result<()> {
    if let Some(parent) = to.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::copy(from, to).with_context(|| format!("copy {} -> {}", from.display(), to.display()))?;
    Ok(())
}

/// Reports a package that cannot be built because its optional tool is
/// missing: a notice, or an error when `NUNTIO_PACKAGE_STRICT=1` (CI), so a
/// release cannot go out without it.
fn skipped(message: &str) -> Result<()> {
    ensure!(
        std::env::var_os("NUNTIO_PACKAGE_STRICT").is_none_or(|v| v != "1"),
        "{message}; not allowed with NUNTIO_PACKAGE_STRICT=1"
    );
    eprintln!("{message}");
    Ok(())
}

fn package() -> Result<()> {
    let dist = root().join("dist");
    fs::create_dir_all(&dist)?;
    let version = package_version()?;
    match std::env::consts::OS {
        "linux" => package_linux(&dist, &version),
        "macos" => package_macos(&dist, &version),
        "windows" => package_windows(&dist, &version),
        os => bail!("packaging for {os} is not supported"),
    }
}

/// License notices of the dependencies in the binaries (about.toml,
/// about.hbs), written once per run to `target/` (`target/package` is
/// wiped by the macOS package). Needs cargo-about.
fn third_party_licenses() -> Result<PathBuf> {
    ensure!(
        available("cargo-about"),
        "cargo-about not found; packages must ship the licenses of their dependencies (cargo install cargo-about --locked --features cli)"
    );
    let out = root().join("target").join(THIRD_PARTY);
    run(Command::new(env!("CARGO"))
        .current_dir(root())
        .args([
            "about",
            "generate",
            "--locked",
            "--fail",
            "-m",
            "crates/nuntio/Cargo.toml",
            "-c",
            "about.toml",
            "-o",
        ])
        .arg(&out)
        .arg("about.hbs"))?;
    Ok(out)
}

/// Files shipped in every archive next to the binary.
fn copy_docs(to: &Path, notices: &Path) -> Result<()> {
    for file in ["LICENSE-MIT", "LICENSE-APACHE"] {
        copy(&root().join(file), &to.join(file))?;
    }
    copy(notices, &to.join(THIRD_PARTY))?;
    Ok(())
}

fn package_linux(dist: &Path, version: &str) -> Result<()> {
    let binary = cargo_build(None)?;
    let notices = third_party_licenses()?;
    let arch = std::env::consts::ARCH;
    let assets = root().join("assets");
    let stage = root().join("target/package");
    let base = format!("{NAME}-{version}-{arch}-linux");

    // tar.gz with an FHS-like layout: bin/, lib/nuntio/, share/applications,
    // share/icons.
    let tree = stage.join(&base);
    fresh_dir(&tree)?;
    install_linux_tree(&tree, &binary, &assets)?;
    copy_docs(&tree, &notices)?;
    let tarball = dist.join(format!("{base}.tar.gz"));
    run(Command::new("tar")
        .arg("-czf")
        .arg(&tarball)
        .arg("-C")
        .arg(&stage)
        .arg(&base))?;

    // .deb, if cargo-deb is installed (metadata in crates/nuntio/Cargo.toml).
    // The file name keeps `-dev.N`; the package version has `~dev.N`.
    if available("cargo-deb") {
        run(Command::new(env!("CARGO"))
            .current_dir(root())
            .args(["deb", "-p", NAME, "--no-build", "--deb-version"])
            .arg(deb_version(version))
            .arg("--output")
            .arg(dist.join(format!("{NAME}_{version}-1_{}.deb", deb_arch(arch)))))?;
    } else {
        skipped("cargo-deb not found, skipping .deb (cargo install cargo-deb)")?;
    }

    // AppImage, if appimagetool is available (or $APPIMAGETOOL points to it).
    let appimagetool = std::env::var("APPIMAGETOOL").unwrap_or_else(|_| "appimagetool".into());
    if available(&appimagetool) {
        let appdir = stage.join("AppDir");
        fresh_dir(&appdir)?;
        install_linux_tree(&appdir.join("usr"), &binary, &assets)?;
        copy_docs(&appdir.join("usr/share/doc").join(NAME), &notices)?;
        copy(
            &assets.join("nuntio.desktop"),
            &appdir.join("nuntio.desktop"),
        )?;
        copy(
            &assets.join("icons/png/256.png"),
            &appdir.join("nuntio.png"),
        )?;
        let apprun = appdir.join("AppRun");
        fs::write(
            &apprun,
            "#!/bin/sh\nexec \"$(dirname \"$(readlink -f \"$0\")\")/usr/bin/nuntio\" \"$@\"\n",
        )?;
        make_executable(&apprun)?;
        run(Command::new(&appimagetool)
            .env("ARCH", arch)
            .arg(&appdir)
            .arg(dist.join(format!("{base}.AppImage"))))?;
    } else {
        skipped("appimagetool not found, skipping AppImage")?;
    }
    eprintln!("packages written to {}", dist.display());
    Ok(())
}

/// The files every Linux package installs below `prefix`: the binary in
/// `bin/`, the helpers in `lib/nuntio/`, the desktop entry, metainfo and
/// icons in `share/`.
fn install_linux_tree(prefix: &Path, binary: &Path, assets: &Path) -> Result<()> {
    copy(binary, &prefix.join("bin").join(NAME))?;
    for helper in HELPERS {
        copy(
            &helper_of(binary, helper),
            &prefix.join("lib").join(NAME).join(helper),
        )?;
    }
    install_desktop_files(assets, &prefix.join("share"))
}

fn install_desktop_files(assets: &Path, share: &Path) -> Result<()> {
    copy(
        &assets.join("nuntio.desktop"),
        &share.join("applications/nuntio.desktop"),
    )?;
    copy(
        &assets.join("nuntio.metainfo.xml"),
        &share.join(format!("metainfo/{METAINFO_ID}.metainfo.xml")),
    )?;
    copy(
        &assets.join("icon.svg"),
        &share.join(format!("icons/hicolor/scalable/apps/{NAME}.svg")),
    )?;
    for size in LINUX_ICON_SIZES {
        copy(
            &assets.join(format!("icons/png/{size}.png")),
            &share.join(format!("icons/hicolor/{size}x{size}/apps/{NAME}.png")),
        )?;
    }
    Ok(())
}

#[cfg(unix)]
fn make_executable(path: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(0o755))?;
    Ok(())
}

#[cfg(not(unix))]
fn make_executable(_path: &Path) -> Result<()> {
    Ok(())
}

fn package_macos(dist: &Path, version: &str) -> Result<()> {
    // Universal binary for Intel and Apple Silicon.
    let intel = cargo_build(Some("x86_64-apple-darwin"))?;
    let arm = cargo_build(Some("aarch64-apple-darwin"))?;
    let notices = third_party_licenses()?;
    let stage = root().join("target/package");
    fresh_dir(&stage)?;

    let app = stage.join("nuntio.app/Contents");
    fs::create_dir_all(app.join("MacOS"))?;
    let helpers = HELPERS.map(|h| (helper_of(&intel, h), helper_of(&arm, h), h));
    for (intel, arm, name) in [(intel.clone(), arm.clone(), NAME)]
        .into_iter()
        .chain(helpers)
    {
        run(Command::new("lipo")
            .arg("-create")
            .arg(&intel)
            .arg(&arm)
            .arg("-output")
            .arg(app.join("MacOS").join(name)))?;
    }
    copy(
        &root().join("assets/icons/nuntio.icns"),
        &app.join("Resources/nuntio.icns"),
    )?;
    let plist = fs::read_to_string(root().join("assets/Info.plist"))?
        .replace("@VERSION@", numeric_version(version));
    fs::write(app.join("Info.plist"), plist)?;
    // Ad-hoc signature (no identity): binds Info.plist and resources to the
    // bundle. Unsigned universal bundles are reported as "damaged" on Apple
    // Silicon instead of just "from an unidentified developer". The helpers
    // are signed first, as nested executables.
    for helper in HELPERS {
        run(Command::new("codesign")
            .args(["--force", "--sign", "-"])
            .arg(app.join("MacOS").join(helper)))?;
    }
    run(Command::new("codesign")
        .args(["--force", "--sign", "-"])
        .arg(stage.join("nuntio.app")))?;
    copy_docs(&stage, &notices)?;

    // Disk image with the app and a link to /Applications for drag-install.
    #[cfg(unix)]
    std::os::unix::fs::symlink("/Applications", stage.join("Applications"))?;
    let dmg = dist.join(format!("{NAME}-{version}-macos-universal.dmg"));
    // LZMA-compressed (ULMO, macOS 10.15+): the smallest read-only format.
    // diskutil fails on UDZO with this content (error 156) and has no
    // option to overwrite an existing image.
    match fs::remove_file(&dmg) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
        _ => {}
    }
    if diskutil_image_available() {
        run(Command::new("diskutil")
            .args([
                "image",
                "create",
                "from",
                "--format",
                "ULMO",
                "--volumeName",
                NAME,
            ])
            .arg(&stage)
            .arg(&dmg))?;
    } else {
        // Deprecated since `diskutil image` exists; kept for older macOS.
        run(Command::new("hdiutil")
            .args(["create", "-volname", NAME, "-format", "ULMO", "-srcfolder"])
            .arg(&stage)
            .arg(&dmg))?;
    }
    eprintln!("package written to {}", dmg.display());
    Ok(())
}

/// `diskutil image` replaces `hdiutil create` on recent macOS versions.
fn diskutil_image_available() -> bool {
    Command::new("diskutil")
        .args(["image", "create", "from", "--help"])
        .output()
        .is_ok_and(|o| o.status.success())
}

fn package_windows(dist: &Path, version: &str) -> Result<()> {
    let binary = cargo_build(None)?;
    let notices = third_party_licenses()?;
    let stage = root()
        .join("target/package")
        .join(format!("{NAME}-{version}"));
    fresh_dir(&stage)?;
    copy(&binary, &stage.join(format!("{NAME}.exe")))?;
    for helper in HELPERS {
        copy(
            &helper_of(&binary, helper),
            &stage.join(format!("{helper}.exe")),
        )?;
    }
    let wsl_helper = binary.with_file_name("nuntio-wsl");
    ensure!(
        wsl_helper.is_file(),
        "nuntio-wsl was not built; it needs `rustup target add x86_64-unknown-linux-musl`"
    );
    copy(&wsl_helper, &stage.join("nuntio-wsl"))?;
    // nuntio-wsl links Rust's bundled musl statically.
    copy(
        &root().join("assets/musl/COPYRIGHT"),
        &stage.join("LICENSE-musl.txt"),
    )?;
    copy_docs(&stage, &notices)?;
    let zip = dist.join(format!(
        "{NAME}-{version}-{}-windows.zip",
        std::env::consts::ARCH
    ));
    // Windows' bsdtar writes zip archives with `-a`.
    run(Command::new("tar")
        .arg("-a")
        .arg("-cf")
        .arg(&zip)
        .arg("-C")
        .arg(stage.parent().expect("stage has a parent"))
        .arg(stage.file_name().expect("stage has a name")))?;
    eprintln!("package written to {}", zip.display());

    // Installer, if Inno Setup is installed (or $ISCC points to ISCC.exe).
    if let Some(iscc) = find_iscc() {
        run(Command::new(iscc)
            .arg(format!("/DVersion={version}"))
            .arg(format!("/DNumericVersion={}", numeric_version(version)))
            .arg(format!("/DStage={}", stage.display()))
            .arg(format!("/DOutputDir={}", dist.display()))
            .arg(format!(
                "/DOutputBase={NAME}-{version}-{}-windows-setup",
                std::env::consts::ARCH
            ))
            .arg(root().join("assets/nuntio.iss")))?;
        eprintln!("installer written to {}", dist.display());
    } else {
        skipped("Inno Setup not found, skipping installer (winget install JRSoftware.InnoSetup)")?;
    }
    Ok(())
}

/// The Inno Setup compiler: `$ISCC`, `ISCC.exe` on PATH, or the default
/// install locations. ISCC has no `--version`, so `available` can't be used.
fn find_iscc() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("ISCC") {
        return Some(path.into());
    }
    let installed = ["ProgramFiles(x86)", "ProgramFiles", "LOCALAPPDATA"]
        .into_iter()
        .filter_map(std::env::var_os)
        .flat_map(|dir| {
            let dir = PathBuf::from(dir);
            [
                dir.join("Inno Setup 6/ISCC.exe"),
                dir.join("Programs/Inno Setup 6/ISCC.exe"),
            ]
        });
    on_path("ISCC.exe").or_else(|| installed.into_iter().find(|path| path.is_file()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn about_accepts_the_licenses_deny_allows() {
        let deny = fs::read_to_string(root().join("deny.toml")).unwrap();
        let about = fs::read_to_string(root().join("about.toml")).unwrap();
        let allow = deny
            .split("allow = [")
            .nth(1)
            .unwrap()
            .split(']')
            .next()
            .unwrap();
        for id in allow
            .lines()
            .filter_map(|l| l.trim().strip_prefix('"')?.split('"').next())
        {
            assert!(
                about.contains(&format!("\"{id}\"")),
                "add {id} to about.toml"
            );
        }
    }

    #[test]
    fn metainfo_lists_the_current_version() {
        let metainfo = fs::read_to_string(root().join("assets/nuntio.metainfo.xml")).unwrap();
        let newest = metainfo
            .split("<release version=\"")
            .nth(1)
            .and_then(|rest| rest.split('"').next());
        assert_eq!(
            newest,
            Some(version().unwrap().as_str()),
            "add a <release> for the new version to assets/nuntio.metainfo.xml"
        );
    }

    #[test]
    fn dev_versions_become_package_versions() {
        assert!(is_dev_version("0.3.11-dev.5"));
        for bad in [
            "0.3.11",
            "0.3-dev.5",
            "0.3.11-dev.",
            "0.3.11-dev.x",
            "0.3.x-dev.1",
        ] {
            assert!(!is_dev_version(bad), "{bad}");
        }
        assert_eq!(numeric_version("0.3.11-dev.5"), "0.3.11");
        assert_eq!(deb_version("0.3.11-dev.5"), "0.3.11~dev.5-1");
        assert_eq!(numeric_version("0.3.10"), "0.3.10");
        assert_eq!(deb_version("0.3.10"), "0.3.10-1");
        assert_eq!(deb_arch("x86_64"), "amd64");
        assert_eq!(deb_arch("aarch64"), "arm64");
        assert_eq!(deb_arch("riscv64"), "riscv64");
    }

    #[test]
    fn groups_entries_by_category() {
        let log = "added\tAdd tabs\n\tRefactor internals\nfixed\tFix crash\nadded\tAdd splits\n";
        assert_eq!(
            format_changelog(log),
            "### Added\n\n- Add tabs\n- Add splits\n\n### Fixed\n\n- Fix crash\n\n"
        );
    }

    #[test]
    fn config_page_gets_front_matter_and_site_links() {
        let page = site_config_page(
            "# Configuration reference\n\nSee the [defaults](../README.md#keyboard-shortcuts).\n",
        )
        .unwrap();
        let (front, body) = page.split_once("+++\n\n").unwrap();
        assert!(front.starts_with("+++\ntitle = \"Configuration reference\"\n"));
        assert!(front.contains("\ndescription = "));
        assert_eq!(
            body,
            "See the [defaults](@/docs/getting-started.md#keyboard-shortcuts).\n"
        );
    }

    #[test]
    fn config_page_points_screenshots_at_the_site() {
        let page = site_config_page(
            "# Configuration reference\n![Themes](../assets/screenshots/themes.png)\n",
        )
        .unwrap();
        assert!(page.ends_with("![Themes](../../screenshots/themes.png)\n"));
    }

    #[test]
    fn config_page_rejects_unknown_repo_links() {
        assert!(site_config_page("# Configuration reference\n[x](../CONTRIBUTING.md)\n").is_err());
    }
}
