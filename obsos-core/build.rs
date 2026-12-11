//! Версия Servo для «О программе» — из корневого Cargo.toml (`servo = { version
//! = "=X.Y.Z" … }`), чтобы при переходе на новый Servo не править её руками.

fn main() {
    let manifest = std::path::Path::new(&std::env::var("CARGO_MANIFEST_DIR").unwrap()).join("../Cargo.toml");
    println!("cargo:rerun-if-changed={}", manifest.display());
    let text = std::fs::read_to_string(&manifest).unwrap_or_default();
    let version = text
        .lines()
        .find_map(|l| l.trim().strip_prefix("servo = { version = \"="))
        .and_then(|rest| rest.split('"').next())
        .unwrap_or("?");
    // «0.9.0» → «0.9.0»; показывается как есть.
    println!("cargo:rustc-env=OBSOS_SERVO_VERSION={version}");
}
