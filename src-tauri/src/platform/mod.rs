//! OS-specific code (ADR 0026). The rest of the app uses `platform::<module>` and never names
//! an operating system: each one provides the same modules, and `mod.rs` picks this build's.
//! Calls to an OS API belong under that OS's folder only (`tests` checks it).

#[cfg(windows)]
mod windows;

#[cfg(windows)]
pub use self::windows::{
    acl, autostart, certstore, credential, disk, dpapi, elevate, files, hosts_file, job, ports,
    process, random, version_info,
};

#[cfg(test)]
mod tests {
    use std::path::Path;

    fn visit(dir: &Path, found: &mut Vec<String>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                if !path.ends_with("platform") {
                    visit(&path, found);
                }
            } else if path.extension().is_some_and(|e| e == "rs")
                // Test code may use the OS directly to set up a situation.
                && !path.file_name().is_some_and(|n| n == "tests.rs")
            {
                let text = std::fs::read_to_string(&path).unwrap();
                let code = text.split("#[cfg(test)]\nmod ").next().unwrap_or_default();
                for (i, line) in code.lines().enumerate() {
                    let line = line.trim_start();
                    if !line.starts_with("//")
                        && ["std::os::", "windows::Win32", "windows_registry", "libc::"]
                            .iter()
                            .any(|api| line.contains(api))
                    {
                        found.push(format!("{}:{}: {line}", path.display(), i + 1));
                    }
                }
            }
        }
    }

    #[test]
    fn os_apis_are_only_used_in_the_platform_layer() {
        let mut found = Vec::new();
        visit(
            &Path::new(env!("CARGO_MANIFEST_DIR")).join("src"),
            &mut found,
        );
        assert!(found.is_empty(), "move these to platform/: {found:#?}");
    }
}
