use std::io::Read;

use batlehub_core::ports::ExtractedManifest;
use bytes::Bytes;

use super::readme;

/// The pack archive's own decoder bound (`registry::caffeine`): a pack is at
/// most 64 MiB unpacked, and a window above 2^24 was refused at publish.
const MAX_UNPACKED_BYTES: u64 = 64 * 1024 * 1024;
const ZSTD_WINDOW_LOG_MAX: u32 = 24;

/// A pack's files sit at the archive root, so its README is `README.md`
/// there — the file caffeine shows for a pack (RFC 0055 §6.3).
pub(super) fn extract_caffeine_manifest(data: &Bytes) -> ExtractedManifest {
    let readme = zstd::stream::read::Decoder::new(&data[..])
        .and_then(|mut d| d.window_log_max(ZSTD_WINDOW_LOG_MAX).map(|()| d))
        .ok()
        .and_then(|d| {
            readme::readme_from_tar(
                tar::Archive::new(d.take(MAX_UNPACKED_BYTES)),
                readme::root_readme_matcher(0),
            )
        });
    ExtractedManifest {
        readme,
        ..ExtractedManifest::default()
    }
}

#[cfg(test)]
mod tests {
    use super::super::readme::fixtures::plain_tar;
    use super::*;

    fn tar_zst(entries: &[(&str, &[u8])]) -> Bytes {
        Bytes::from(zstd::stream::encode_all(&plain_tar(entries)[..], 3).unwrap())
    }

    #[test]
    fn the_pack_root_readme_is_read_and_a_nested_one_is_not() {
        let data = tar_zst(&[
            ("pipelines/README.md", b"# a pipeline".as_slice()),
            ("pack.yaml", b"name: p\nversion: 1.0.0\n".as_slice()),
            ("README.md", b"# the pack".as_slice()),
        ]);
        assert_eq!(
            extract_caffeine_manifest(&data).readme.unwrap().content,
            "# the pack"
        );
    }

    #[test]
    fn not_zstd_is_no_readme() {
        assert!(extract_caffeine_manifest(&Bytes::from_static(b"plain"))
            .readme
            .is_none());
    }
}
