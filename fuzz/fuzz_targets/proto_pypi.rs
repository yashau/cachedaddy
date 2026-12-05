//! Python packages (`PyPI`): normalised names, the simple index in HTML and JSON and their file URL
//! rewrite, and files at old proxies' URLs (`legacy_files`) found on a page as the cache serves it.
//!
//! Input: a request and a document, framed as `cachedaddy_fuzz::protocol` describes.

#![no_main]

use std::sync::LazyLock;

use cachedaddy_fuzz::protocol::Target;

static TARGET: LazyLock<Target> = LazyLock::new(|| {
    Target::new(
        &cachedaddy_proto_pypi::Factory,
        "index_paths = ['/simple', '/index']\nlegacy_files = ['project', 'flat']",
        &["pypi.org", "files.pythonhosted.org"],
    )
});

libfuzzer_sys::fuzz_target!(|data: &[u8]| TARGET.run(data));
