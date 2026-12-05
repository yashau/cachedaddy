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
pub mod coordination;
pub mod dns01;
pub mod metadata;
pub mod serve;
pub mod support;

/// Declares one test per case of the coordinator suite ([`coordination`]) for a
/// [`coordination::CoordinatorHarness`].
#[macro_export]
macro_rules! coordinator_tests {
    ($harness:ty) => {
        $crate::__coordinator_cases!(
            $harness;
            one_lease_per_key_under_contention,
            renew_extends_and_keeps_the_token,
            a_lapsed_lease_is_taken_over,
            a_lapsed_lease_not_taken_over_renews,
            release_frees_the_key,
            blob_and_sweep_leases_are_exclusive,
            read_leases_are_shared_and_reported,
        );
    };
}

#[doc(hidden)]
#[macro_export]
macro_rules! __coordinator_cases {
    ($harness:ty; $($case:ident),* $(,)?) => {
        $(
            #[::tokio::test(flavor = "multi_thread", worker_threads = 2)]
            async fn $case() {
                if let Some(reason) =
                    <$harness as $crate::coordination::CoordinatorHarness>::skip()
                {
                    println!("skipped: {reason}");
                    return;
                }
                $crate::coordination::$case::<$harness>().await;
            }
        )*
    };
}

/// Declares one test per case of the DNS-01 provider suite ([`dns01`]) for a
/// [`dns01::Dns01Harness`].
#[macro_export]
macro_rules! dns01_provider_tests {
    ($harness:ty) => {
        $crate::__dns01_cases!(
            $harness;
            present_then_clean_up,
            presenting_twice_is_idempotent,
            cleaning_up_a_missing_record_succeeds,
            records_at_one_name_are_independent,
            concurrent_names,
            refused_credentials_are_unauthenticated,
            a_service_that_went_away_is_unavailable,
        );
    };
}

#[doc(hidden)]
#[macro_export]
macro_rules! __dns01_cases {
    ($harness:ty; $($case:ident),* $(,)?) => {
        $(
            #[::tokio::test(flavor = "multi_thread", worker_threads = 2)]
            async fn $case() {
                if let Some(reason) = <$harness as $crate::dns01::Dns01Harness>::skip() {
                    println!("skipped: {reason}");
                    return;
                }
                $crate::dns01::$case::<$harness>().await;
            }
        )*
    };
}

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
            local_files,
        );

        /// Runs `large_put_child` alone in a child process, so its memory is measured with no
        /// other test beside it.
        ///
        /// This is the slow test of a blob store suite, and on a CI runner the slowness is the
        /// disk's: a put fsyncs its 64 MiB object (that is the durability being tested, not
        /// waste), and that fsync waits for whatever else the runner is writing back. Measured
        /// on GitHub-hosted runners: 0.3 s when the disk is idle, 0.8 to 4.7 s straight after a
        /// build, 2.6 s with 3 GB of other unsynced writes pending. Nothing in the store sleeps,
        /// retries or waits on a lock. A time of seconds here is expected; it is not a bug.
        #[test]
        fn large_streamed_put_has_bounded_memory() {
            if let Some(reason) = <$harness as $crate::blob::BlobHarness>::skip() {
                println!("skipped: {reason}");
                return;
            }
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
            orphaned_size_follows_the_orphans,
            strays_are_adopted_as_orphans,
            shared_blob_kept_while_referenced,
            orphans_are_forgotten_in_two_steps,
            orphans_are_listed_oldest_first,
            concurrent_writers_keep_counts,
            insert_never_replaces,
            concurrent_inserts_insert_once,
            entries_listed_by_prefix,
            state_documents,
            blob_caches_name_who_refers,
            schema_version_checked_on_open,
            stats_flushes_add_up,
            stats_queries_filter_and_order,
            stats_pruned_by_period,
            stats_start_is_the_first_cache_row,
            concurrent_stats_flushes_sum,
            group_usage_follows_the_entries,
            concurrent_group_writers_keep_counts,
            shared_budgets_keep_their_limit,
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
                if let Some(reason) = <$harness as $crate::blob::BlobHarness>::skip() {
                    println!("skipped: {reason}");
                    return;
                }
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
                if let Some(reason) = <$harness as $crate::metadata::MetadataHarness>::skip() {
                    println!("skipped: {reason}");
                    return;
                }
                $crate::metadata::$case::<$harness>().await;
            }
        )*
    };
}
