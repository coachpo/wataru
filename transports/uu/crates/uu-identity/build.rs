// A distributor can bind its application profile to the binary. Only the
// input path (not the JSON or key) is passed through Cargo directives. Source
// builds default to the loopback test profile; release distribution builds
// point WATARU_UU_APPLICATION at src/netease.json.
use std::{env, path::PathBuf};

fn main() {
    println!("cargo::rerun-if-env-changed=WATARU_UU_APPLICATION");
    let file = match env::var_os("WATARU_UU_APPLICATION") {
        Some(path) => {
            let path = PathBuf::from(path);
            assert!(
                path.is_absolute(),
                "WATARU_UU_APPLICATION needs an absolute path"
            );
            path
        }
        None => PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src/loopback.json"),
    };
    let path = file
        .to_str()
        .filter(|s| !s.contains(['\n', '\r']))
        .expect("invalid application path");
    println!("cargo::rerun-if-changed={path}");
    println!("cargo::rustc-env=WATARU_UU_BUNDLED_APPLICATION={path}");
}
