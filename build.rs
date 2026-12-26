fn main() {
    // On macOS, add Homebrew's lib paths so the linker can find optional ffmpeg.
    #[cfg(all(target_os = "macos", feature = "ffmpeg"))]
    {
        let brew_prefix = |args: &[&str]| -> Option<String> {
            let output = std::process::Command::new("brew")
                .arg("--prefix")
                .args(args)
                .output()
                .ok()?;
            if !output.status.success() {
                return None;
            }
            let prefix = String::from_utf8(output.stdout).ok()?;
            let prefix = prefix.trim().to_owned();
            if prefix.is_empty() {
                None
            } else {
                Some(prefix)
            }
        };

        for args in [&[][..], &["ffmpeg"][..]] {
            if let Some(prefix) = brew_prefix(args) {
                println!("cargo:rustc-link-search={prefix}/lib");
            }
        }
    }
}
