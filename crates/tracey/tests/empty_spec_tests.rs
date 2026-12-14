use std::fs;
use std::path::Path;
use std::process::{Command, Output};

fn write(root: &Path, relative: &str, content: &str) {
    let path = root.join(relative);
    fs::create_dir_all(path.parent().expect("file has a parent")).expect("create parent");
    fs::write(path, content).expect("write file");
}

fn config(prefix_line: &str) -> String {
    format!(
        "specs (\n  {{\n    name test\n{prefix_line}    include (spec.md)\n    impls (\n      {{\n        name rust\n        include (src/**/*.rs)\n      }}\n    )\n  }}\n)\n"
    )
}

fn project(root: &Path, prefix_line: &str, spec: &str) {
    write(root, ".config/tracey/config.styx", &config(prefix_line));
    write(root, "spec.md", spec);
    write(root, "src/lib.rs", "pub fn handler() {}\n");
}

fn query(root: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_tracey"))
        .arg("query")
        .arg(root)
        .arg("--no-daemon")
        .args(args)
        .output()
        .expect("tracey runs")
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn configured_prefix(root: &Path) -> String {
    let output = query(root, &["--json", "config"]);
    assert_eq!(output.status.code(), Some(0), "{}", stdout(&output));
    let config: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("config is JSON");
    config["specs"][0]["prefix"]
        .as_str()
        .expect("the spec has a prefix")
        .to_string()
}

const NO_REQUIREMENT: &str = "# Spec\n\nNo requirement is written yet.\n";

fn assert_valid_and_empty(root: &Path) {
    let validate = query(root, &["validate"]);
    assert_eq!(validate.status.code(), Some(0), "{}", stdout(&validate));
    assert!(
        stdout(&validate).contains("✓ test/rust: No validation errors found"),
        "{}",
        stdout(&validate)
    );

    let status = query(root, &["status"]);
    assert_eq!(status.status.code(), Some(0), "{}", stdout(&status));
    assert!(
        stdout(&status).contains("test/rust: 0 of 0 requirements are covered."),
        "{}",
        stdout(&status)
    );

    let json_status = query(root, &["--json", "status"]);
    let json: serde_json::Value =
        serde_json::from_slice(&json_status.stdout).expect("status is JSON");
    assert_eq!(json["impls"][0]["totalRules"], 0);
}

// r[verify config.spec.prefix+3]
#[test]
fn a_spec_without_requirements_is_valid_and_empty_with_prefix_r() {
    let project_dir = tempfile::tempdir().expect("temporary project");
    let root = project_dir.path();
    project(root, "", NO_REQUIREMENT);

    assert_valid_and_empty(root);
    assert_eq!(configured_prefix(root), "r");
}

// r[verify config.spec.prefix+3]
#[test]
fn a_spec_without_requirements_takes_its_configured_prefix() {
    let project_dir = tempfile::tempdir().expect("temporary project");
    let root = project_dir.path();
    project(root, "    prefix shm\n", NO_REQUIREMENT);

    assert_valid_and_empty(root);
    assert_eq!(configured_prefix(root), "shm");
}

// r[verify config.spec.prefix+3]
#[test]
fn a_configured_prefix_that_differs_from_the_markers_is_an_error_naming_both() {
    let project_dir = tempfile::tempdir().expect("temporary project");
    let root = project_dir.path();
    project(
        root,
        "    prefix shm\n",
        "# Spec\n\nr[alpha.one]\nOne MUST hold.\n",
    );

    let validate = query(root, &["validate"]);
    let printed = format!(
        "{}{}",
        stdout(&validate),
        String::from_utf8_lossy(&validate.stderr)
    );
    assert!(!validate.status.success(), "{printed}");
    assert!(
        printed.contains("Spec 'test' configures `prefix shm`, but its requirement markers use the prefix `r`."),
        "{printed}"
    );
}
