//! The shared conformance suites every cachedaddy plugin passes, so backends of one trait cannot
//! drift apart.
//!
//! Each suite is a set of async cases generic over a *harness*: the backend's tests implement the
//! harness (a fresh, empty instance on whatever it needs: a temporary directory, a bucket, a
//! database schema) and invoke the suite's macro once, which declares one test per case:
//!
//! ```ignore
//! struct Fs { _dir: tempfile::TempDir, store: Arc<dyn BlobStore> }
//!
//! impl cachedaddy_conformance::blob::BlobHarness for Fs { /* ... */ }
//!
//! cachedaddy_conformance::blob_store_tests!(Fs);
//! ```
//!
//! The harness is the only backend-specific part, so the S3 and PostgreSQL backends run these
//! same cases against `RustFS` and `PostgreSQL` in CI. The calling crate needs `tokio` as a
//! dev-dependency with the `macros` and `rt-multi-thread` features.

pub mod blob;
pub mod metadata;
pub mod support;

/// Declares one test per case of the blob store suite ([`blob`]) for a [`blob::BlobHarness`].
#[macro_export]
macro_rules! blob_store_tests {
    ($harness:ty) => {
        $crate::__blob_cases!(
            $harness;
            put_get_head_delete,
            absent_objects,
            list_by_prefix,
            ranges_at_the_edges,
            put_is_idempotent,
            mismatches_are_rejected,
            concurrent_puts_of_one_digest,
            no_partial_object_is_visible,
        );

        /// Runs `large_put_child` alone in a child process, so its memory is measured with no
        /// other test beside it.
        #[test]
        fn large_streamed_put_has_bounded_memory() {
            $crate::support::run_in_own_process(concat!(module_path!(), "::large_put_child"));
        }

        #[::tokio::test(flavor = "multi_thread", worker_threads = 2)]
        #[ignore = "run in its own process by large_streamed_put_has_bounded_memory"]
        async fn large_put_child() {
            $crate::blob::large_streamed_put::<$harness>().await;
        }
    };
}

/// Declares one test per case of the metadata store suite ([`metadata`]) for a
/// [`metadata::MetadataHarness`].
#[macro_export]
macro_rules! metadata_store_tests {
    ($harness:ty) => {
        $crate::__metadata_cases!(
            $harness;
            entries_put_get_replace,
            renewal_keeps_one_reference,
            touches_arrive_in_batches,
            eviction_views,
            long_listings_stay_in_order,
            evict_entries_and_blobs,
            shared_blob_kept_while_referenced,
            orphans_are_forgotten_in_two_steps,
            concurrent_writers_keep_counts,
            schema_version_checked_on_open,
        );
    };
}

#[doc(hidden)]
#[macro_export]
macro_rules! __blob_cases {
    ($harness:ty; $($case:ident),* $(,)?) => {
        $(
            #[::tokio::test(flavor = "multi_thread", worker_threads = 2)]
            async fn $case() {
                $crate::blob::$case::<$harness>().await;
            }
        )*
    };
}

#[doc(hidden)]
#[macro_export]
macro_rules! __metadata_cases {
    ($harness:ty; $($case:ident),* $(,)?) => {
        $(
            #[::tokio::test(flavor = "multi_thread", worker_threads = 2)]
            async fn $case() {
                $crate::metadata::$case::<$harness>().await;
            }
        )*
    };
}
