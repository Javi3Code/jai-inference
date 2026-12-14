//! Resolution of the external process tools `doctor` and `e2e` shell out
//! to (`pgrep`, `lsof`): `PATH` first, then a documented fallback when that
//! file exists. Nothing here hardcodes an absolute path as the only option,
//! and a tool that cannot be resolved is reported as `None` so the caller
//! can give an explicit, actionable message instead of an empty result.

use std::path::PathBuf;

/// Resolve `name` through `PATH` first, then `fallback` when that file
/// exists. `None` when neither is there.
pub fn resolve(name: &str, fallback: &str) -> Option<PathBuf> {
    on_path(name).or_else(|| {
        let fallback = PathBuf::from(fallback);
        fallback.is_file().then_some(fallback)
    })
}

/// The first `PATH` directory whose `name` entry is a file.
fn on_path(name: &str) -> Option<PathBuf> {
    std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
        .map(|dir| dir.join(name))
        .find(|candidate| candidate.is_file())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_tool_on_path_resolves_without_the_fallback() {
        // `sh` is on PATH everywhere; the fallback names a path that does
        // not exist, so only the PATH lookup can succeed.
        let resolved = resolve("sh", "/no/such/dir/sh").expect("sh is on PATH");
        assert!(resolved.is_file());
        assert_ne!(resolved, PathBuf::from("/no/such/dir/sh"));
    }

    #[test]
    fn the_fallback_is_used_when_path_has_nothing() {
        // A tool no PATH can provide: the documented fallback wins when the
        // file exists.
        let resolved =
            resolve("omlx-client-no-such-tool", "/bin/sh").expect("the fallback file exists");
        assert_eq!(resolved, PathBuf::from("/bin/sh"));
    }

    #[test]
    fn a_missing_tool_reports_none_instead_of_an_empty_result() {
        assert!(resolve("omlx-client-no-such-tool", "/no/such/dir/tool").is_none());
    }
}
