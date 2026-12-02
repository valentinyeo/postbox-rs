use crate::PlatformError;
use std::path::{Path, PathBuf};

/// Returns `None` on cancellation or on platforms without a native picker.
pub fn pick_attachment_file() -> Result<Option<PathBuf>, PlatformError> {
    #[cfg(windows)]
    {
        crate::win::shell::pick_attachment_file()
    }
    #[cfg(not(windows))]
    {
        Ok(None)
    }
}

/// Video extensions the OS player may be handed: never an executable or an NTFS stream.
pub fn external_video_extension_allowed(path: &Path) -> bool {
    let Some(raw) = path.to_str() else {
        return false;
    };
    let filename = raw.rsplit(['/', '\\']).next().unwrap_or("");
    let extension = filename.rsplit_once('.').map(|(_, ext)| ext).unwrap_or("");
    !raw.contains('\0')
        && !filename.contains(':')
        && [
            "mp4", "m4v", "mov", "webm", "mkv", "avi", "wmv", "mpeg", "mpg", "3gp",
        ]
        .iter()
        .any(|allowed| extension.eq_ignore_ascii_case(allowed))
}

pub fn open_external_video(path: &Path) -> Result<(), PlatformError> {
    if !external_video_extension_allowed(path) {
        return Err(PlatformError::InvalidPath);
    }
    #[cfg(windows)]
    {
        crate::win::shell::open_external_file(path)
    }
    #[cfg(not(windows))]
    {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn external_video_rejects_executables_and_alternate_streams() {
        for path in [
            "clip.mp4.exe",
            "clip.mp4:evil.mp4",
            "clip.mp4\\evil.exe",
            "clip.mp4\0.mp4",
        ] {
            assert!(open_external_video(Path::new(path)).is_err(), "{path:?}");
            assert!(
                !external_video_extension_allowed(Path::new(path)),
                "{path:?}"
            );
        }
        for path in [
            "clip.MP4",
            "C:\\Users\\me\\Downloads\\talk.webm",
            "media/a.b.mov",
        ] {
            assert!(
                external_video_extension_allowed(Path::new(path)),
                "{path:?}"
            );
        }
    }

    #[cfg(not(windows))]
    #[test]
    fn portable_shell_is_a_no_op() {
        assert!(pick_attachment_file().unwrap().is_none());
        assert!(open_external_video(Path::new("clip.MP4")).is_ok());
    }
}
