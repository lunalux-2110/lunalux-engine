//! Finds the machine's DNS-SD library, and refuses in words when it is not
//! there.
//!
//! macOS carries `dns_sd.h`'s implementation in libSystem, so nothing is
//! linked and nothing is probed: the API is simply present. Everywhere
//! else it lives in `libdns_sd.so`, which on a Linux box is
//! `avahi-compat-libdns_sd` — the same symbol names and shapes wrapped
//! around Avahi, which is why `src/dnssd/sys.rs` did not have to change to
//! gain a second platform (LX-01 §6, LX-04).
//!
//! # The two cfgs this emits
//!
//! - `lunalux_dnssd` — there is a DNS-SD API to call. Without it the crate
//!   compiles the stubs in `sys.rs` and discovery reports itself
//!   unavailable rather than failing to build.
//! - `lunalux_dnssd_bonjour` — the backend is Apple's *complete* API. It is
//!   not merely "is this macOS": avahi-compat implements most of
//!   `dns_sd.h` but has never shipped `DNSServiceGetAddrInfo`, and it
//!   answers `kDNSServiceErr_Unsupported` to the local-only interface
//!   index. Both differences are decided here, once, so the wrapper above
//!   can say which backend it has instead of guessing from the target
//!   triple. A Linux box that one day installs Apple's own mDNSResponder
//!   headers gets the full path without an edit.
//!
//! # Why a missing package is a build error and not another stub
//!
//! LX-03's refusal style: a build that cannot do the thing says which
//! package to install, in one line, at the moment it is cheapest to fix.
//! Silently degrading to "discovery unavailable" on a machine that has
//! Avahi running and only wants a `-dev` package would hide the one-word
//! fix behind a runtime message nobody reads until the bench day. The
//! escape hatch for a genuinely mDNS-less machine is `LUNALUX_NO_DNSSD=1`,
//! which restores the stubs deliberately rather than by accident.

use std::path::{Path, PathBuf};
use std::process::Command;

/// The one apt package that supplies `libdns_sd.so` on a Debian or Ubuntu
/// box, named in full because naming it is the entire point of the
/// refusal below.
const APT_PACKAGE: &str = "libavahi-compat-libdnssd-dev";

fn main() {
    println!("cargo::rerun-if-changed=build.rs");
    println!("cargo::rustc-check-cfg=cfg(lunalux_dnssd)");
    println!("cargo::rustc-check-cfg=cfg(lunalux_dnssd_bonjour)");
    println!("cargo::rerun-if-env-changed=LUNALUX_NO_DNSSD");

    let target_os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();

    // macOS: libSystem has it, and has had since 10.3. Nothing to link,
    // nothing to look for, and deliberately no probe that could ever make
    // this platform's answer depend on what is installed.
    if target_os == "macos" {
        println!("cargo::rustc-cfg=lunalux_dnssd");
        println!("cargo::rustc-cfg=lunalux_dnssd_bonjour");
        return;
    }

    if std::env::var_os("LUNALUX_NO_DNSSD").is_some() {
        println!(
            "cargo::warning=LUNALUX_NO_DNSSD is set: building without DNS-SD. LunaLux will \
             report network discovery as unavailable and devices must be named by address."
        );
        return;
    }

    let Some(library) = find_library() else {
        refuse(&target_os);
    };
    if let Some(directory) = library.search_path {
        println!("cargo::rustc-link-search=native={}", directory.display());
    }
    println!("cargo::rustc-link-lib=dns_sd");
    println!("cargo::rustc-cfg=lunalux_dnssd");
    if library.is_bonjour {
        println!("cargo::rustc-cfg=lunalux_dnssd_bonjour");
    }
}

/// Where `libdns_sd` was found, and whose implementation it is.
struct Library {
    /// `None` when the linker's own defaults already cover it, which is
    /// the normal case for a distribution package.
    search_path: Option<PathBuf>,
    is_bonjour: bool,
}

/// Looks for `libdns_sd.so` itself, in the directory `pkg-config` names
/// first and then the usual ones.
///
/// It is the library file that is checked rather than the `.pc` file,
/// because that is what the linker will need: `libdns_sd.so` without a
/// version suffix is the development symlink, which is to say it is
/// exactly the thing the `-dev` package adds and the thing whose absence
/// this refuses over.
fn find_library() -> Option<Library> {
    let search_path = pkg_config_dir()
        .into_iter()
        .chain(well_known_dirs())
        .find(|directory| directory.join("libdns_sd.so").is_file())?;
    // The header is not needed to link — every signature is transcribed in
    // `sys.rs` — but it is what says whose implementation this is.
    let header = pkg_config_include_dirs()
        .into_iter()
        .chain(
            ["/usr/include", "/usr/local/include"]
                .into_iter()
                .map(PathBuf::from),
        )
        .map(|directory| directory.join("dns_sd.h"))
        .find(|header| header.is_file());
    Some(Library {
        is_bonjour: header.as_deref().is_some_and(header_has_get_addr_info),
        search_path: Some(search_path),
    })
}

/// Only the compat package publishes a `.pc` file. Apple's own
/// distribution does not, so a machine running real mDNSResponder falls
/// through to the well-known directories and is identified by its header.
fn pkg_config(flag: &str) -> Vec<PathBuf> {
    let prefix = if flag.starts_with("--libs") {
        "-L"
    } else {
        "-I"
    };
    Command::new("pkg-config")
        .args([flag, "--silence-errors", "avahi-compat-libdns_sd"])
        .output()
        .ok()
        .filter(|output| output.status.success())
        .map(|output| {
            String::from_utf8_lossy(&output.stdout)
                .split_whitespace()
                .filter_map(|flag| flag.strip_prefix(prefix).map(PathBuf::from))
                .collect()
        })
        .unwrap_or_default()
}

fn pkg_config_dir() -> Vec<PathBuf> {
    pkg_config("--libs-only-L")
}

fn pkg_config_include_dirs() -> Vec<PathBuf> {
    pkg_config("--cflags-only-I")
}

fn well_known_dirs() -> Vec<PathBuf> {
    let arch = std::env::var("CARGO_CFG_TARGET_ARCH").unwrap_or_default();
    let multiarch = format!("{arch}-linux-gnu");
    vec![
        PathBuf::from("/usr/lib").join(&multiarch),
        PathBuf::from("/lib").join(&multiarch),
        PathBuf::from("/usr/local/lib"),
        PathBuf::from("/usr/lib"),
    ]
}

/// Whether this `dns_sd.h` describes Apple's complete API.
///
/// `DNSServiceGetAddrInfo` is the marker because it is exactly the call
/// avahi-compat lacks: absent from its header and absent from its exported
/// symbols, so a build that assumed it would fail at the link line with an
/// undefined symbol rather than anywhere useful.
fn header_has_get_addr_info(header: &Path) -> bool {
    println!("cargo::rerun-if-changed={}", header.display());
    std::fs::read_to_string(header)
        .map(|text| text.contains("DNSServiceGetAddrInfo"))
        .unwrap_or(false)
}

/// Stops the build with the fix in it.
///
/// `eprintln!` and a non-zero exit rather than a `panic!`: cargo shows a
/// failed build script's stderr as it stands, so the operator reads the
/// three lines that matter instead of a panic location, a thread id and
/// an invitation to set `RUST_BACKTRACE`. LX-03's refusal style — the
/// message a person needs, and nothing addressed to a debugger.
fn refuse(target_os: &str) -> ! {
    let install = if target_os == "linux" {
        format!("\n    sudo apt install {APT_PACKAGE}\n")
    } else {
        String::new()
    };
    eprintln!(
        "\nLunaLux needs the system's DNS-SD library to find devices on the network,\n\
         and this machine has no libdns_sd.so.\n\
         {install}\n\
         It is the Bonjour-compatible face of Avahi: the same dns_sd.h that macOS\n\
         ships, so nothing in LunaLux changes but the link line. The daemon itself\n\
         (avahi-daemon) is what answers at runtime.\n\n\
         To build without network discovery instead — devices named by address, no\n\
         browsing — set LUNALUX_NO_DNSSD=1.\n"
    );
    std::process::exit(1)
}
