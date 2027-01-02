//! Bundler entry point, run from `crates/plugin`:
//!   `cargo xtask bundle vxt-plugin --release`            host target only
//!   `cargo xtask bundle-universal vxt-plugin --release`  macOS, x86_64 + aarch64 lipo'd
//!
//! `nice_plug_xtask::main` finds the workspace root by walking up to the outermost `Cargo.toml`,
//! which is the main emu workspace above this crate. This crate is its own workspace, so the
//! build and bundle steps are called directly from its folder instead.
//!
//! On macOS a `VXT Emulator.component` (Audio Unit v2) is written next to the CLAP and VST3
//! bundles. nice-plug has no AU support: the component reuses the CLAP binary, which also exports
//! `GetPluginFactoryAUV2` (see `clap_wrapper::export_auv2!` in the plugin crate), and only needs
//! its own Info.plist.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::Command;

const PACKAGE: &str = "vxt-plugin";
const NAME: &str = "VXT Emulator";

fn main() -> nice_plug_xtask::Result<()> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().expect("xtask lives in crates/plugin/xtask");
    std::env::set_current_dir(root)?;
    let mut argv = std::env::args().skip(1);
    let command = argv.next().unwrap_or_default();
    let release = std::env::args().any(|a| a == "--release");
    let args: Vec<String> = if release { vec!["--release".into()] } else { Vec::new() };
    let packages = [PACKAGE.to_string()];
    match command.as_str() {
        "bundle" => {
            nice_plug_xtask::build(&packages, &args)?;
            nice_plug_xtask::bundle(&target_dir(), PACKAGE, &args, false)?;
            component_on_macos()?;
        }
        "bundle-universal" => {
            // Each slice is built with an explicit --target so that `bundle` can lipo the two
            // binaries together from target/<triple>/<profile>.
            for triple in ["x86_64-apple-darwin", "aarch64-apple-darwin"] {
                let mut slice_args = args.clone();
                slice_args.push(format!("--target={triple}"));
                nice_plug_xtask::build(&packages, &slice_args)?;
            }
            nice_plug_xtask::bundle(&target_dir(), PACKAGE, &args, true)?;
            component_on_macos()?;
        }
        other => {
            eprintln!("unknown command '{other}'; expected 'bundle' or 'bundle-universal'");
            std::process::exit(2);
        }
    }
    Ok(())
}

/// Where cargo builds: `CARGO_TARGET_DIR` when set, `target` otherwise (relative to crates/plugin).
fn target_dir() -> PathBuf {
    std::env::var_os("CARGO_TARGET_DIR").map_or_else(|| PathBuf::from("target"), PathBuf::from)
}

fn component_on_macos() -> std::io::Result<()> {
    if !cfg!(target_os = "macos") {
        return Ok(());
    }
    // Relative to crates/plugin: main sets the working directory there.
    let manifest = std::fs::read_to_string("Cargo.toml")?;
    let version = manifest
        .lines()
        .find_map(|l| l.strip_prefix("version = \"")?.strip_suffix('"'))
        .ok_or_else(|| std::io::Error::other("no version in Cargo.toml"))?;
    let bundled = target_dir().join("bundled");
    let bundled = bundled.as_path();
    write_component(bundled, version)?;
    eprintln!("Created an AU bundle at '{}'", bundled.join(format!("{NAME}.component")).display());
    Ok(())
}

/// `version` without its pre-release suffix: `0.2.6` for `0.2.6-beta.1`.
fn release_part(version: &str) -> &str {
    version.split_once('-').map_or(version, |(release, _)| release)
}

/// Packs `major.minor.patch` into the AU version integer, one byte each (`0x00MMmmpp`). The integer
/// has no room for a pre-release suffix, so a beta packs like its release.
fn au_version(version: &str) -> Option<u32> {
    let mut parts = release_part(version).split('.').map(|p| p.parse::<u8>().ok());
    let (major, minor, patch) = (parts.next()??, parts.next()??, parts.next()??);
    if parts.next().is_some() {
        return None;
    }
    Some((u32::from(major) << 16) | (u32::from(minor) << 8) | u32::from(patch))
}

fn au_info_plist(version: &str, packed: u32) -> String {
    // CFBundleVersion takes numbers and dots only.
    let build = release_part(version);
    let mut p = String::new();
    p.push_str(concat!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n",
        "<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n",
        "<plist version=\"1.0\">\n<dict>\n",
    ));
    let _ = write!(
        p,
        "\t<key>CFBundleDevelopmentRegion</key>\n\t<string>English</string>\n\
         \t<key>CFBundleExecutable</key>\n\t<string>{NAME}</string>\n\
         \t<key>CFBundleIdentifier</key>\n\t<string>dev.vxt.emulator.component</string>\n\
         \t<key>CFBundleInfoDictionaryVersion</key>\n\t<string>6.0</string>\n\
         \t<key>CFBundleName</key>\n\t<string>{NAME}</string>\n\
         \t<key>CFBundlePackageType</key>\n\t<string>BNDL</string>\n\
         \t<key>CFBundleSignature</key>\n\t<string>????</string>\n\
         \t<key>CFBundleShortVersionString</key>\n\t<string>{version}</string>\n\
         \t<key>CFBundleVersion</key>\n\t<string>{build}</string>\n\
         \t<key>AudioComponents</key>\n\t<array>\n\t\t<dict>\n\
         \t\t\t<key>description</key>\n\t\t\t<string>{NAME}</string>\n\
         \t\t\t<key>factoryFunction</key>\n\t\t\t<string>GetPluginFactoryAUV2</string>\n\
         \t\t\t<key>manufacturer</key>\n\t\t\t<string>VXTe</string>\n\
         \t\t\t<key>name</key>\n\t\t\t<string>Zerosize Audio: {NAME}</string>\n\
         \t\t\t<key>subtype</key>\n\t\t\t<string>Vsxt</string>\n\
         \t\t\t<key>type</key>\n\t\t\t<string>aumu</string>\n\
         \t\t\t<key>version</key>\n\t\t\t<integer>{packed}</integer>\n\
         \t\t\t<key>tags</key>\n\t\t\t<array>\n\t\t\t\t<string>Synthesizer</string>\n\t\t\t</array>\n\
         \t\t</dict>\n\t\t<dict>\n\
         \t\t\t<key>description</key>\n\t\t\t<string>{NAME} FX</string>\n\
         \t\t\t<key>factoryFunction</key>\n\t\t\t<string>GetPluginFactoryAUV2_1</string>\n\
         \t\t\t<key>manufacturer</key>\n\t\t\t<string>VXTe</string>\n\
         \t\t\t<key>name</key>\n\t\t\t<string>Zerosize Audio: {NAME} FX</string>\n\
         \t\t\t<key>subtype</key>\n\t\t\t<string>Vsxf</string>\n\
         \t\t\t<key>type</key>\n\t\t\t<string>aumf</string>\n\
         \t\t\t<key>version</key>\n\t\t\t<integer>{packed}</integer>\n\
         \t\t\t<key>tags</key>\n\t\t\t<array>\n\t\t\t\t<string>Effects</string>\n\t\t\t</array>\n\
         \t\t</dict>\n\t</array>\n",
    );
    p.push_str("</dict>\n</plist>\n");
    p
}

/// Builds `<bundled>/VXT Emulator.component` from the CLAP bundle's binary and ad-hoc signs it.
fn write_component(bundled: &Path, version: &str) -> std::io::Result<()> {
    let source = bundled.join(format!("{NAME}.clap/Contents/MacOS/{NAME}"));
    let binary = std::fs::read(&source).map_err(|e| {
        std::io::Error::new(
            e.kind(),
            format!("cannot read '{}': {e}; run the bundle step first to create the CLAP bundle", source.display()),
        )
    })?;
    let packed = au_version(version)
        .ok_or_else(|| std::io::Error::other(format!("version '{version}' is not major.minor.patch")))?;
    let bundle = bundled.join(format!("{NAME}.component"));
    if bundle.exists() {
        std::fs::remove_dir_all(&bundle)?;
    }
    let contents = bundle.join("Contents");
    std::fs::create_dir_all(contents.join("MacOS"))?;
    std::fs::write(contents.join("MacOS").join(NAME), binary)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(contents.join("MacOS").join(NAME), std::fs::Permissions::from_mode(0o755))?;
    }
    std::fs::write(contents.join("Info.plist"), au_info_plist(version, packed))?;
    std::fs::write(contents.join("PkgInfo"), "BNDL????")?;
    match Command::new("codesign").args(["-f", "-s", "-"]).arg(&bundle).status() {
        Ok(s) if s.success() => {}
        _ => eprintln!("Could not sign '{}'", bundle.display()),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn au_version_packs_major_minor_patch() {
        assert_eq!(au_version("0.1.3"), Some(259));
        assert_eq!(au_version("1.2.3"), Some(0x01_02_03));
        assert_eq!(au_version("0.2.6-beta.1"), Some(0x00_02_06));
        assert_eq!(au_version("0.1"), None);
        assert_eq!(au_version("x.1.3"), None);
    }

    #[test]
    fn au_plist_keeps_the_beta_suffix_out_of_the_build_version() {
        let p = au_info_plist("0.2.6-beta.1", 518);
        assert!(p.contains("<key>CFBundleShortVersionString</key>\n\t<string>0.2.6-beta.1</string>"));
        assert!(p.contains("<key>CFBundleVersion</key>\n\t<string>0.2.6</string>"));
    }

    #[test]
    fn au_plist_names_the_component() {
        let p = au_info_plist("0.1.3", 259);
        for s in [
            "<string>aumu</string>",
            "<string>Vsxt</string>",
            "<string>VXTe</string>",
            "<string>Zerosize Audio: VXT Emulator</string>",
            "<string>GetPluginFactoryAUV2</string>",
            "<string>dev.vxt.emulator.component</string>",
            "<integer>259</integer>",
            "<string>0.1.3</string>",
            "<string>BNDL</string>",
            "<string>????</string>",
            "<key>CFBundleInfoDictionaryVersion</key>\n\t<string>6.0</string>",
            "<key>CFBundleDevelopmentRegion</key>\n\t<string>English</string>",
            "<string>Synthesizer</string>",
        ] {
            assert!(p.contains(s), "missing {s}");
        }
    }

    #[test]
    fn au_plist_has_the_effect_component() {
        let p = au_info_plist("0.1.3", 259);
        for s in [
            "<string>aumf</string>",
            "<string>Vsxf</string>",
            "<string>GetPluginFactoryAUV2_1</string>",
            "<string>Zerosize Audio: VXT Emulator FX</string>",
            "<string>Effects</string>",
        ] {
            assert!(p.contains(s), "missing {s}");
        }
        assert_eq!(p.matches("<string>aumu</string>").count(), 1);
        assert_eq!(p.matches("<string>Vsxt</string>").count(), 1);
    }

    #[test]
    fn write_component_needs_the_clap_bundle() {
        let dir = std::env::temp_dir().join(format!("vxt-au-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let err = write_component(&dir, "0.1.3").unwrap_err();
        assert!(err.to_string().contains("VXT Emulator.clap"), "{err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn write_component_lays_out_the_bundle() {
        let dir = std::env::temp_dir().join(format!("vxt-au-layout-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let macos = dir.join("VXT Emulator.clap/Contents/MacOS");
        std::fs::create_dir_all(&macos).unwrap();
        std::fs::write(macos.join("VXT Emulator"), b"fake binary").unwrap();
        write_component(&dir, "0.1.3").unwrap();
        let contents = dir.join("VXT Emulator.component/Contents");
        let exe = contents.join("MacOS/VXT Emulator");
        assert_eq!(std::fs::read(&exe).unwrap(), b"fake binary");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_ne!(std::fs::metadata(&exe).unwrap().permissions().mode() & 0o111, 0);
        }
        assert_eq!(std::fs::read_to_string(contents.join("PkgInfo")).unwrap(), "BNDL????");
        assert!(std::fs::read_to_string(contents.join("Info.plist")).unwrap().contains("<string>0.1.3</string>"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
