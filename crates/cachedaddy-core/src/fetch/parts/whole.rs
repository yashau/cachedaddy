//! The rest of an object fetched in parts, from a part answered whole (R20): a `200` of the whole
//! object, read from byte 0, of which only what lies past the contiguous prefix the parts already
//! spooled is written. It is hashed as what the spool holds and clients are served: the prefix
//! read back from the spool, then the answer's bytes past it. So an answer from another copy of
//! the object, taken under another validator because a known digest pins the object, is checked
//! together with the bytes already served, never on its own.

use cachedaddy_api::Checksum;

use super::super::spool::Spool;
use super::super::stream::next;
use super::super::upstream::Answer;
use super::super::{Hashes, Inner, Job, every_algorithm};

impl Inner {
    /// Reads `whole`, an answer of the whole object of `size` bytes, into `spool` past `have`
    /// (the prefix spooled already), hashing the prefix from the spool and the rest as it
    /// arrives (in every algorithm when `all`, beside the expected digests' own), and publishes
    /// how far the contiguous bytes reach. Its hashes and length, or why it failed (logged).
    pub(super) async fn rest_whole(
        &self,
        job: &Job,
        whole: Answer,
        spool: &Spool,
        (have, size): (u64, u64),
        (expected, all): (&[Checksum], bool),
        publish: &mut impl FnMut(u64),
    ) -> Result<(Hashes, u64), String> {
        let route = &job.route;
        // The prefix is all on disk: past the floor only what is written from here on may be
        // relayed through memory.
        let mut hashes = spool
            .fold(
                0,
                have,
                Hashes::new(expected, every_algorithm(job, all)),
                Hashes::update,
            )
            .await
            .map_err(|error| {
                self.spool_failed(route, &error, "cannot read the spool back");
                format!("cannot read the spool: {error}")
            })?;
        let mut body = whole.into_stream(&self.metrics);
        let mut written = 0u64;
        while let Some(chunk) = next(&mut body).await {
            let chunk = chunk.map_err(|error| {
                tracing::warn!(cache = %route.name, key = %job.key.key, %error, "upstream body failed");
                error.to_string()
            })?;
            let len = chunk.len() as u64;
            if written + len > size {
                return Err(format!("more than the {size} bytes upstream declared"));
            }
            // What the prefix holds already is neither written nor hashed again.
            if written + len > have {
                let skip = have.saturating_sub(written);
                let piece = chunk.slice(usize::try_from(skip).unwrap_or(0)..);
                hashes.update(&piece);
                self.stream_write(route, spool, written + skip, piece, true)
                    .await
                    .map_err(|error| {
                        self.spool_failed(route, &error, "cannot write the spool");
                        format!("cannot spool: {error}")
                    })?;
            }
            written += len;
            publish(written.max(have));
        }
        if written != size {
            return Err(format!(
                "{written} bytes arrived, not the {size} upstream declared"
            ));
        }
        Ok((hashes, size))
    }
}
