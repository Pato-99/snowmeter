fn main() {
    version_and_release_source();
    linker_be_nice();
    // make sure linkall.x is the last linker script (otherwise might cause problems with flip-link)
    println!("cargo:rustc-link-arg=-Tlinkall.x");
}

fn linker_be_nice() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() > 1 {
        let kind = &args[1];
        let what = &args[2];

        match kind.as_str() {
            "undefined-symbol" => match what.as_str() {
                what if what.starts_with("_defmt_") => {
                    eprintln!();
                    eprintln!(
                        "💡 `defmt` not found - make sure `defmt.x` is added as a linker script and you have included `use defmt_rtt as _;`"
                    );
                    eprintln!();
                }
                "_stack_start" => {
                    eprintln!();
                    eprintln!("💡 Is the linker script `linkall.x` missing?");
                    eprintln!();
                }
                what if what.starts_with("esp_rtos_") => {
                    eprintln!();
                    eprintln!(
                        "💡 `esp-radio` has no scheduler enabled. Make sure you have initialized `esp-rtos` or provided an external scheduler."
                    );
                    eprintln!();
                }
                "embedded_test_linker_file_not_added_to_rustflags" => {
                    eprintln!();
                    eprintln!(
                        "💡 `embedded-test` not found - make sure `embedded-test.x` is added as a linker script for tests"
                    );
                    eprintln!();
                }
                "free"
                | "malloc"
                | "calloc"
                | "get_free_internal_heap_size"
                | "malloc_internal"
                | "realloc_internal"
                | "calloc_internal"
                | "free_internal" => {
                    eprintln!();
                    eprintln!(
                        "💡 Did you forget the `esp-alloc` dependency or didn't enable the `compat` feature on it?"
                    );
                    eprintln!();
                }
                _ => (),
            },
            // we don't have anything helpful for "missing-lib" yet
            _ => {
                std::process::exit(1);
            }
        }

        std::process::exit(0);
    }

    println!(
        "cargo:rustc-link-arg=--error-handling-script={}",
        std::env::current_exe().unwrap().display()
    );
}

/// Firmware version and OTA release source, passed to the firmware as environment variables.
///
/// - `SNOWMETER_FW_VERSION`: `FW_VERSION` if set (the release workflow sets it from the tag),
///   else `git describe --tags --dirty` without the leading `v`, else `<Cargo version>-dev`.
/// - `SNOWMETER_OTA_REPO`: `OTA_REPO` (`owner/name`) if set, else parsed from the `origin`
///   remote when it points to GitHub; empty disables update checks.
/// - `SNOWMETER_OTA_BASE_URL`: `OTA_BASE_URL`, for testing with a local HTTPS server.
fn version_and_release_source() {
    for var in ["FW_VERSION", "OTA_REPO", "OTA_BASE_URL"] {
        println!("cargo:rerun-if-env-changed={var}");
    }
    for path in [".git/HEAD", ".git/refs", ".git/index", "ota-public-key.txt"] {
        if std::path::Path::new(path).exists() {
            println!("cargo:rerun-if-changed={path}");
        }
    }

    let env = |name: &str| std::env::var(name).ok().filter(|v| !v.trim().is_empty());
    let version = env("FW_VERSION")
        .or_else(|| git(&["describe", "--tags", "--dirty", "--match", "v[0-9]*"]))
        .map(|v| v.trim_start_matches('v').to_string())
        .unwrap_or_else(|| format!("{}-dev", std::env::var("CARGO_PKG_VERSION").unwrap()));
    let repo = env("OTA_REPO")
        .or_else(|| git(&["remote", "get-url", "origin"]).and_then(|url| github_repo(&url)))
        .unwrap_or_default();

    println!("cargo:rustc-env=SNOWMETER_FW_VERSION={version}");
    println!("cargo:rustc-env=SNOWMETER_OTA_REPO={repo}");
    println!(
        "cargo:rustc-env=SNOWMETER_OTA_BASE_URL={}",
        env("OTA_BASE_URL")
            .unwrap_or_default()
            .trim_end_matches('/')
    );
}

fn git(args: &[&str]) -> Option<String> {
    let out = std::process::Command::new("git").args(args).output().ok()?;
    let s = String::from_utf8(out.stdout).ok()?.trim().to_string();
    (out.status.success() && !s.is_empty()).then_some(s)
}

/// `owner/name` from `https://github.com/owner/name(.git)` or `git@github.com:owner/name(.git)`.
fn github_repo(url: &str) -> Option<String> {
    let path = url
        .strip_prefix("https://github.com/")
        .or_else(|| url.strip_prefix("git@github.com:"))
        .or_else(|| url.strip_prefix("ssh://git@github.com/"))?;
    let path = path.trim_end_matches('/').trim_end_matches(".git");
    (path.split('/').count() == 2).then(|| path.to_string())
}
