use std::{fs, path::Path};

#[cfg(feature = "build_gamescope")]
use std::path::PathBuf;

#[cfg(all(not(feature = "download_deps_latest"), feature = "download_deps"))]
use sha2::{Digest, Sha256};

#[cfg(feature = "download_deps")]
enum ArchFmt {
    TarBz2,
    Tar,
    SevenZ,
}

#[cfg(feature = "download_deps")]
struct Dep {
    repo: &'static str,
    asset_contains: &'static str,
    archive_name: &'static str,
    format: ArchFmt,
    #[allow(dead_code)]
    static_url: &'static str,
    #[allow(dead_code)]
    static_hash: &'static str,
    marker: &'static str,              // skip download if this exists
    rename_from: Option<&'static str>, // gbe extracts to "release/", rename it
}

#[cfg(feature = "download_deps")]
const DEPS: &[Dep] = &[
    Dep {
        repo: "Detanup01/gbe_fork",
        asset_contains: "emu-linux-release.tar.bz2",
        archive_name: "emu-linux-release.tar.bz2",
        format: ArchFmt::TarBz2,
        static_url: "https://github.com/Detanup01/gbe_fork/releases/download/release-2026_08_23/emu-linux-release.tar.bz2",
        static_hash: "ae1a950c650464e3efa533ab8ba446d575962b8f1045d4f289f7a54393e55282",
        marker: "gbe-linux/regular/x64/steamclient.so",
        rename_from: Some("gbe-linux"),
    },
    Dep {
        repo: "Detanup01/gbe_fork",
        asset_contains: "emu-win-release.7z",
        archive_name: "emu-win-release.7z",
        format: ArchFmt::SevenZ,
        static_url: "https://github.com/Detanup01/gbe_fork/releases/download/release-2026_08_23/emu-win-release.7z",
        static_hash: "812dd5f6edd3f175219cc9836e55c1ef4154854a00fb0a6ff197254b85579baf",
        marker: "gbe-win/steamclient_experimental/steamclient.dll",
        rename_from: Some("gbe-win"),
    },
    Dep {
        repo: "Open-Wine-Components/umu-launcher",
        asset_contains: "umu-launcher-",
        archive_name: "umu-launcher-latest-zipapp.tar",
        format: ArchFmt::Tar,
        static_url: "https://github.com/Open-Wine-Components/umu-launcher/releases/download/1.4.4/umu-launcher-1.4.4-zipapp.tar",
        static_hash: "eb590691841f7fad3fc3ad8fd5db4ccb87849fe7948e62b28ece7a4ee48cc851",
        marker: "umu/umu-run",
        rename_from: None,
    },
];

// (src relative to project root, dst relative to target dir)
const BUNDLE: &[(&str, &str)] = &[
    // goldberg linux
    (
        "deps/releases/gbe-linux/regular/x64/steamclient.so",
        "res/goldberg/linux64/steamclient.so",
    ),
    (
        "deps/releases/gbe-linux/regular/x86/steamclient.so",
        "res/goldberg/linux32/steamclient.so",
    ),
    // goldberg windows
    (
        "deps/releases/gbe-win/steamclient_experimental/steamclient.dll",
        "res/goldberg/win/steamclient.dll",
    ),
    (
        "deps/releases/gbe-win/steamclient_experimental/steamclient64.dll",
        "res/goldberg/win/steamclient64.dll",
    ),
    (
        "deps/releases/gbe-win/steamclient_experimental/GameOverlayRenderer.dll",
        "res/goldberg/win/GameOverlayRenderer.dll",
    ),
    (
        "deps/releases/gbe-win/steamclient_experimental/GameOverlayRenderer64.dll",
        "res/goldberg/win/GameOverlayRenderer64.dll",
    ),
    // umu
    ("deps/releases/umu/umu-run", "bin/umu-run"),
];

macro_rules! build_println {
    ($($arg:tt)*) => {
        println!("cargo:warning={}", format!($($arg)*));
    };
}

fn main() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let deps_dir = root.join("deps/");
    fs::create_dir_all(&deps_dir).expect(&format!("failed to create directory: {:?}", deps_dir));

    #[cfg(feature = "download_deps")]
    #[allow(deprecated)]
    rustls::crypto::ring::default_provider().install_default().unwrap();

    #[cfg(feature = "download_deps")]
    for dep in DEPS {
        let releases_dir = deps_dir.join("releases/");
        fs::create_dir_all(&releases_dir)
            .expect(&format!("failed to create directory: {:?}", releases_dir));

        fetch_dep(&releases_dir, dep).unwrap_or_else(|e| {
            panic!(
                "failed to fetch {} from {}: {e}",
                dep.asset_contains, dep.repo
            );
        });
    }

    // cargo puts OUT_DIR a few levels deep, walk up to the profile dir (target/release/)
    let target_dir = Path::new(&std::env::var("OUT_DIR").unwrap())
        .ancestors()
        .nth(4)
        .unwrap()
        .to_path_buf();

    #[cfg(feature = "build_gamescope")]
    build_gamescope(&deps_dir, &target_dir);

    for &(src, dst) in BUNDLE {
        let from = root.join(src);
        let to = target_dir.join(dst);
        fs::create_dir_all(to.parent().unwrap()).unwrap();
        if from.exists() {
            fs::copy(&from, &to).unwrap_or_else(|e| {
                build_println!("Continuing without it, but existing file for build {} failed to copy to {} due to: {e}", from.display(), to.display());
                0
            });
        } else {
            build_println!(
                "Build skipping copying file {} due to it being inaccessable or not downloaded.",
                from.display()
            );
        }
    }
}

/// Apply local fixes to the dependency checkouts before building them.
/// Only runs when `deps/deps.patch` exists; a patch that no longer applies
/// (e.g. already applied, or fixed upstream) is not fatal.
#[cfg(feature = "build_gamescope")]
fn apply_patches(deps_dir: &Path) {
    let patch = deps_dir.join("deps.patch");
    if !patch.exists() {
        return;
    }

    match std::process::Command::new("git")
        .arg("apply")
        .arg(&patch)
        .status()
    {
        Ok(status) if status.success() => {
            build_println!("Applied {}", patch.display());
        }
        Ok(_) => {
            build_println!(
                "git apply {} failed (possibly already applied); continuing.",
                patch.display()
            );
        }
        Err(e) => {
            build_println!(
                "Failed to run git apply for {}: {e}; continuing.",
                patch.display()
            );
        }
    }
}

#[cfg(feature = "build_gamescope")]
fn build_gamescope(deps_dir: &Path, target_dir: &PathBuf) {
    use std::process::Command;

    apply_patches(deps_dir); // Apply our own custom fixes for gamescope compilation

    let gamescope_dir = deps_dir.join("gamescope");
    let build_dir = PathBuf::from(std::env::var("OUT_DIR").unwrap()).join("gamescope-build-gcc");

    if !build_dir.join("build.ninja").exists() {
        build_println!("Running meson setup command for gamescope");
        let status = Command::new("meson")
            .arg("setup")
            .arg(&build_dir)
            .arg("-Dinput_emulation=disabled")
            .arg("-Dbenchmark=disabled")
            .arg("-Denable_tests=false")
            .arg("--auto-features=enabled")
            .arg("-Dwerror=false")
            .env("CC", "gcc")
            .env("CXX", "g++")
            .env("CFLAGS", "-Wno-error=switch")
            .env("CXXFLAGS", "-Wno-error=switch")
            .current_dir(&gamescope_dir)
            .status()
            .expect("failed to run 'meson setup' for gamescope");
        assert!(status.success(), "'meson setup' failed for gamescope");
    }

    build_println!("Running ninja to compile gamescope - this can take a while.");
    let status = Command::new("ninja")
        .arg("-C")
        .env("CFLAGS", "-Wno-error=switch")
        .env("CXXFLAGS", "-Wno-error=switch")
        .env("CFLAGS", "-Wno-warn=switch")
        .env("CXXFLAGS", "-Wno-warn=switch")
        .arg(&build_dir)
        .status()
        .expect("failed to run ninja for gamescope");
    assert!(status.success(), "ninja build failed for gamescope");

    const GAMESCOPE_COPY_FILES: &[(&str, &str)] = &[
        ("src/gamescope", "bin/gamescope-kbm"),
        ("src/gamescopereaper", "bin/gamescopereaper"),
    ];

    for &(src, dst) in GAMESCOPE_COPY_FILES {
        let from = build_dir.join(src);
        let to = target_dir.join(dst);
        fs::create_dir_all(to.parent().unwrap()).unwrap();
        if from.exists() {
            fs::copy(&from, &to).unwrap_or_else(|e| {
                build_println!(
                    "Failed to copy gamescope file: {} failed to copy to {} due to: {e}",
                    from.display(),
                    to.display()
                );
                0
            });
        } else {
            build_println!(
                "Build skipping copying file {} due to it being inaccessable or compile error.",
                from.display()
            );
        }
    }
}

#[cfg(all(not(feature = "download_deps_latest"), feature = "download_deps"))]
fn get_file_hash(file_path: &Path) -> String {
    let mut f = fs::File::open(file_path).unwrap();

    let mut h = Sha256::new();
    let mut buf = [0u8; 8192];

    while let Ok(n) = std::io::Read::read(&mut f, &mut buf) {
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }

    let hash = h.finalize();
    let hex: String = hash.iter().map(|b| format!("{:02x}", b)).collect();

    hex
}

#[cfg(feature = "download_deps")]
fn fetch_dep(releases_dir: &Path, dep: &Dep) -> Result<(), Box<dyn std::error::Error>> {
    if releases_dir.join(dep.marker).exists() {
        return Ok(());
    }

    #[cfg(feature = "download_deps_latest")]
    let url = find_release_asset(dep.repo, dep.asset_contains)?;
    #[cfg(not(feature = "download_deps_latest"))]
    let url = dep.static_url;

    let archive = releases_dir.join(dep.archive_name);
    download(&url, &archive)?;

    let _ = fs::remove_dir_all(releases_dir.join("release"));
    if let Some(name) = dep.rename_from {
        let _ = fs::remove_dir_all(releases_dir.join(name));
    }

    #[cfg(all(not(feature = "download_deps_latest"), feature = "download_deps"))]
    {
        assert_eq!(get_file_hash(&archive), dep.static_hash);
        build_println!("Hash confirmed as {:?}", dep.static_hash);
    }

    match dep.format {
        ArchFmt::TarBz2 => {
            let f = fs::File::open(&archive)?;
            tar::Archive::new(bzip2::read::BzDecoder::new(f)).unpack(releases_dir)?;
        }
        ArchFmt::Tar => {
            let f = fs::File::open(&archive)?;
            tar::Archive::new(f).unpack(releases_dir)?;
        }
        ArchFmt::SevenZ => {
            sevenz_rust2::decompress_file(&archive, releases_dir)?;
        }
    }

    if let Some(name) = dep.rename_from {
        fs::rename(releases_dir.join("release"), releases_dir.join(name))?;
    }
    fs::remove_file(&archive)?;
    Ok(())
}

#[cfg(feature = "download_deps_latest")]
fn find_release_asset(
    repo: &str,
    name_contains: &str,
) -> Result<String, Box<dyn std::error::Error>> {
    let client = reqwest::blocking::Client::new();
    build_println!("Downloading latest release URL for {repo}...");

    let resp: serde_json::Value = client
        .get(format!(
            "https://api.github.com/repos/{repo}/releases/latest"
        ))
        .header("User-Agent", "partydeck-build")
        .send()?
        .error_for_status()?
        .json()?;

    for asset in resp["assets"].as_array().ok_or("no assets in release")? {
        let name = asset["name"].as_str().unwrap_or("");
        if name.contains(name_contains) {
            return Ok(asset["browser_download_url"]
                .as_str()
                .ok_or("missing download url")?
                .to_string());
        }
    }
    Err(format!("no asset matching '{name_contains}' in {repo}").into())
}

#[cfg(feature = "download_deps")]
fn download(url: &str, dest: &Path) -> Result<(), Box<dyn std::error::Error>> {
    let client = reqwest::blocking::Client::new();

    build_println!(
        "Downloading latest release from {url} to file: {:?}...",
        dest
    );

    let mut resp = client
        .get(url)
        .header("User-Agent", "partydeck-build")
        .send()?
        .error_for_status()?;
    let mut file = fs::File::create(dest)?;
    std::io::copy(&mut resp, &mut file)?;
    Ok(())
}
