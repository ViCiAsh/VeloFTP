#[cfg(feature = "torrent-engine")]
mod engine {
    use libtorrent_sys as lt;

    pub fn libtorrent_version() -> String {
        unsafe {
            let version = lt::ffi::version();
            std::ffi::CStr::from_ptr(version)
                .to_string_lossy()
                .into_owned()
        }
    }
}

#[cfg(not(feature = "torrent-engine"))]
mod engine {
    pub fn libtorrent_version() -> String {
        "libtorrent not available (torrent-engine feature disabled)".to_string()
    }
}

pub use engine::libtorrent_version;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_libtorrent_version_report() {
        let version = libtorrent_version();
        assert!(!version.is_empty());

        #[cfg(feature = "torrent-engine")]
        {
            // When the feature is enabled, we should get an actual version string
            assert!(!version.contains("not available"));
            println!("libtorrent version: {}", version);
        }

        #[cfg(not(feature = "torrent-engine"))]
        {
            // When the feature is disabled, we should get the disabled message
            assert!(version.contains("not available"));
        }
    }
}
