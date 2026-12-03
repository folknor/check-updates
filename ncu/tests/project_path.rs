use std::{fs, process::Command};

#[test]
fn project_path_rejects_a_manifest_file() {
    let project = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR"))
        .expect("create temporary project directory");
    let manifest = project.path().join("package.json");
    fs::write(&manifest, "{}").expect("write package.json fixture");

    for options in [&[][..], &["--json"][..]] {
        let output = Command::new(env!("CARGO_BIN_EXE_ncu"))
            .args(options)
            .arg(&manifest)
            .output()
            .expect("run ncu with a file path");

        assert!(!output.status.success());
        assert!(output.stdout.is_empty());
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("Project path is not a directory"),
            "{stderr}"
        );
    }
}
