//! Install tests: build real images and run each package's `check` command inside them.
//!
//! They need a container engine and network access and take a long time, so they are
//! `#[ignore]`d and only run on request:
//!
//! ```text
//! cargo test --release each_package_installs_on_its_own -- --ignored --nocapture
//! cargo test --release every_package_installs_together -- --ignored --nocapture
//! ```
//!
//! Environment:
//!
//! | variable | meaning |
//! | --- | --- |
//! | `TOOLSHOP_TEST_DISTRO` | distro name or image to build on (default `jazzy`) |
//! | `TOOLSHOP_TEST_PACKAGES` | comma separated packages to test (default: all the distro offers) |
//! | `TOOLSHOP_TEST_SKIP` | comma separated packages to leave out |
//! | `TOOLSHOP_TEST_HEAVY` | `1` to include the packages in [`HEAVY`] |
//! | `TOOLSHOP_TEST_ENGINE` | `podman` or `docker` (default: whichever is found first) |
//! | `TOOLSHOP_TEST_KEEP_IMAGES` | `1` to keep the images instead of removing them |

use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
};

use crate::{
    catalog::{Catalog, Package},
    cli,
    container_builder::BuildOptions,
    distro::Distro,
    engine::ENGINES,
};

/// Packages that download several GB or need a GPU to verify; skipped unless
/// `TOOLSHOP_TEST_HEAVY=1`. A package that requires one of them is skipped as well.
pub const HEAVY: [&str; 3] = ["isaac-sim", "isaac-sim-cache", "genesis"];

/// Account the test images are prepared for.
const TEST_USER: &str = "toolshop-test";

/// Lines of build output shown when a build fails.
const LOG_TAIL: usize = 60;

fn env_list(key: &str) -> Option<Vec<String>> {
    let value = std::env::var(key).ok()?;
    let list: Vec<String> = value
        .split(',')
        .map(str::trim)
        .filter(|item| !item.is_empty())
        .map(str::to_string)
        .collect();
    (!list.is_empty()).then_some(list)
}

fn env_flag(key: &str) -> bool {
    std::env::var(key).is_ok_and(|value| value == "1" || value.eq_ignore_ascii_case("true"))
}

fn engine() -> String {
    if let Ok(engine) = std::env::var("TOOLSHOP_TEST_ENGINE") {
        return engine;
    }
    ENGINES
        .iter()
        .find(|engine| {
            Command::new(engine)
                .arg("--version")
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .is_ok_and(|status| status.success())
        })
        .map(|engine| engine.to_string())
        .expect("install tests need podman or docker on PATH")
}

/// The catalog as checked out: the on-disk `packages/` directory wins over the copy baked
/// into the binary, so editing a recipe does not need a rebuild to be tested.
fn catalog() -> Catalog {
    let dir = PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/packages"));
    Catalog::load_from_dirs(&[dir]).expect("catalog loads")
}

fn distro() -> Distro {
    let wanted = std::env::var("TOOLSHOP_TEST_DISTRO").unwrap_or_else(|_| "jazzy".to_string());
    cli::pick_distro(&Distro::predefined(), Some(&wanted))
        .unwrap_or_else(|err| panic!("unknown test distro {wanted:?}: {err}"))
}

/// Every package `name` pulls in, itself included.
fn closure<'a>(catalog: &'a Catalog, name: &str) -> BTreeSet<&'a str> {
    let mut seen = BTreeSet::new();
    let mut queue = vec![name.to_string()];
    while let Some(name) = queue.pop() {
        if let Some(package) = catalog.get(&name)
            && seen.insert(package.name.as_str())
        {
            queue.extend(package.requires.iter().cloned());
        }
    }
    seen
}

/// Packages under test on `distro`, honouring the environment filters.
fn packages_under_test<'a>(catalog: &'a Catalog, distro: &Distro) -> Vec<&'a Package> {
    let heavy = env_flag("TOOLSHOP_TEST_HEAVY");
    let skip: BTreeSet<String> = env_list("TOOLSHOP_TEST_SKIP")
        .unwrap_or_default()
        .into_iter()
        .collect();

    let candidates: Vec<&Package> = match env_list("TOOLSHOP_TEST_PACKAGES") {
        Some(names) => names
            .iter()
            .map(|name| {
                catalog
                    .get(name)
                    .unwrap_or_else(|| panic!("TOOLSHOP_TEST_PACKAGES names unknown {name:?}"))
            })
            .collect(),
        None => catalog.available_on(Some(distro)),
    };

    candidates
        .into_iter()
        .filter(|package| {
            if !package.is_available_on(distro) {
                eprintln!("skip {}: not available on {}", package.name, distro.name);
                return false;
            }
            if skip.contains(&package.name) {
                eprintln!("skip {}: TOOLSHOP_TEST_SKIP", package.name);
                return false;
            }
            if !heavy
                && let Some(big) = closure(catalog, &package.name)
                    .into_iter()
                    .find(|name| HEAVY.contains(name))
            {
                eprintln!(
                    "skip {}: needs {big} (set TOOLSHOP_TEST_HEAVY=1)",
                    package.name
                );
                return false;
            }
            true
        })
        .collect()
}

fn image_tag(distro: &Distro, label: &str) -> String {
    let safe = |text: &str| {
        text.chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() {
                    c.to_ascii_lowercase()
                } else {
                    '-'
                }
            })
            .collect::<String>()
    };
    format!(
        "localhost/toolshop-test:{}-{}",
        safe(&distro.name),
        safe(label)
    )
}

fn tail(output: &Output) -> String {
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let lines: Vec<&str> = text.lines().collect();
    lines[lines.len().saturating_sub(LOG_TAIL)..].join("\n")
}

/// Render the Containerfile for `names` and build it as `tag`.
fn build(
    engine: &str,
    catalog: &Catalog,
    distro: &Distro,
    names: &[String],
    tag: &str,
    workdir: &Path,
) -> Result<(), String> {
    let (file, warnings) = cli::render_container_file(
        catalog,
        distro,
        names,
        false,
        Some(TEST_USER),
        &BTreeMap::new(),
        BuildOptions::default(),
    )
    .map_err(|err| format!("cannot render the Containerfile: {err:#}"))?;
    if !warnings.is_empty() {
        return Err(format!("rendering warned: {}", warnings.join("; ")));
    }

    std::fs::create_dir_all(workdir).map_err(|err| err.to_string())?;
    let containerfile = workdir.join("Containerfile");
    std::fs::write(&containerfile, file).map_err(|err| err.to_string())?;

    let mut command = Command::new(engine);
    command.arg("build");
    if engine == "podman" {
        // Without the docker format podman ignores `SHELL` and runs `RUN` with /bin/sh.
        command.args(["--format", "docker"]);
    }
    let output = command
        .args(["-t", tag, "-f"])
        .arg(&containerfile)
        .arg(workdir)
        .output()
        .map_err(|err| format!("cannot start {engine}: {err}"))?;
    if output.status.success() {
        Ok(())
    } else {
        Err(format!(
            "build failed ({}), Containerfile in {}:\n{}",
            output.status,
            workdir.display(),
            tail(&output)
        ))
    }
}

/// Run `package`'s check in a fresh container from `tag`. The image's own entrypoint is kept
/// so ROS images source their setup first, as an interactive shell would.
fn check(engine: &str, tag: &str, package: &Package) -> Result<String, String> {
    if package.check.is_empty() {
        return Err("declares no `check`".to_string());
    }
    let output = Command::new(engine)
        // `ping` carries the `cap_net_raw` file capability, and exec fails with EPERM when the
        // container's bounding set lacks it. toolbox containers run privileged, so grant it.
        .args(["run", "--rm", "--cap-add", "NET_RAW", tag])
        .args(["bash", "-c", &package.check])
        .output()
        .map_err(|err| format!("cannot start {engine}: {err}"))?;
    let first_line = |bytes: &[u8]| {
        String::from_utf8_lossy(bytes)
            .lines()
            .find(|line| !line.trim().is_empty())
            .unwrap_or_default()
            .trim()
            .to_string()
    };
    if output.status.success() {
        let line = first_line(&output.stdout);
        Ok(if line.is_empty() {
            first_line(&output.stderr)
        } else {
            line
        })
    } else {
        Err(format!(
            "`{}` failed ({}):\n{}",
            package.check,
            output.status,
            tail(&output)
        ))
    }
}

fn remove_image(engine: &str, tag: &str) {
    if env_flag("TOOLSHOP_TEST_KEEP_IMAGES") {
        return;
    }
    let _ = Command::new(engine)
        .args(["rmi", "-f", tag])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

fn workdir(label: &str) -> PathBuf {
    std::env::temp_dir()
        .join(format!("toolshop-install-test-{}", std::process::id()))
        .join(label)
}

fn report(failures: &[(String, String)], total: usize) {
    if failures.is_empty() {
        eprintln!("\nall {total} package(s) passed");
        return;
    }
    let mut message = format!("\n{} of {total} package(s) failed:\n", failures.len());
    for (name, error) in failures {
        message.push_str(&format!("\n=== {name}\n{error}\n"));
    }
    let names: Vec<&str> = failures.iter().map(|(name, _)| name.as_str()).collect();
    message.push_str(&format!("\nfailed: {}", names.join(",")));
    panic!("{message}");
}

/// One image per package (plus whatever it requires), so a recipe that only works because
/// another package happened to be installed first is caught.
#[test]
#[ignore = "builds container images; run with --ignored"]
fn each_package_installs_on_its_own() {
    let engine = engine();
    let catalog = catalog();
    let distro = distro();
    let packages = packages_under_test(&catalog, &distro);
    if packages.is_empty() {
        eprintln!("nothing to test: every selected package was skipped");
        return;
    }

    let mut failures = Vec::new();
    for (index, package) in packages.iter().enumerate() {
        eprintln!(
            "[{}/{}] {} on {} ...",
            index + 1,
            packages.len(),
            package.name,
            distro.name
        );
        let tag = image_tag(&distro, &package.name);
        let result = build(
            &engine,
            &catalog,
            &distro,
            std::slice::from_ref(&package.name),
            &tag,
            &workdir(&package.name),
        )
        .and_then(|()| check(&engine, &tag, package));
        remove_image(&engine, &tag);
        match result {
            Ok(version) => eprintln!("    ok  {version}"),
            Err(error) => {
                eprintln!("    FAIL {}", error.lines().next().unwrap_or_default());
                failures.push((package.name.clone(), error));
            }
        }
    }
    report(&failures, packages.len());
}

/// One image with every package selected, then every check run against it: proves the
/// recipes coexist in a single Containerfile, which is what users actually build.
#[test]
#[ignore = "builds container images; run with --ignored"]
fn every_package_installs_together() {
    let engine = engine();
    let catalog = catalog();
    let distro = distro();
    let packages = packages_under_test(&catalog, &distro);
    if packages.is_empty() {
        eprintln!("nothing to test: every selected package was skipped");
        return;
    }

    let names: Vec<String> = packages
        .iter()
        .map(|package| package.name.clone())
        .collect();
    eprintln!(
        "building one image on {} with: {}",
        distro.name,
        names.join(",")
    );
    let tag = image_tag(&distro, "all");
    if let Err(error) = build(&engine, &catalog, &distro, &names, &tag, &workdir("all")) {
        remove_image(&engine, &tag);
        panic!("{error}");
    }

    let mut failures = Vec::new();
    for package in &packages {
        match check(&engine, &tag, package) {
            Ok(version) => eprintln!("ok   {:<28} {version}", package.name),
            Err(error) => {
                eprintln!("FAIL {}", package.name);
                failures.push((package.name.clone(), error));
            }
        }
    }
    remove_image(&engine, &tag);
    report(&failures, packages.len());
}

#[test]
fn every_bundled_package_declares_a_check() {
    let missing: Vec<String> = catalog()
        .packages
        .into_iter()
        .filter(|package| package.check.is_empty())
        .map(|package| package.name)
        .collect();
    assert!(missing.is_empty(), "packages without `check`: {missing:?}");
}

#[test]
fn heavy_packages_exist() {
    let catalog = catalog();
    for name in HEAVY {
        assert!(
            catalog.get(name).is_some(),
            "HEAVY names unknown package {name}"
        );
    }
}

#[test]
fn requirements_of_heavy_packages_are_skipped_too() {
    let catalog = catalog();
    assert!(closure(&catalog, "isaac-sim-cache").contains("isaac-sim"));
    assert!(closure(&catalog, "genesis").contains("pip"));
}
