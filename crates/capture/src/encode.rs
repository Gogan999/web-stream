//! What a hardware encoder hands back for each frame.

use std::time::{Duration, Instant};

use bytes::Bytes;

use crate::CaptureError;

/// One frame out of the encoder, with what the capture thread tagged it with when it went in.
pub(crate) struct Encoded<M> {
    pub data: Bytes,
    pub keyframe: bool,
    pub meta: M,
    /// From going in to the bitstream being ready.
    pub encode_time: Duration,
    /// Where the time in [`Self::encode_time`] and before it went.
    pub timing: EncodeTiming,
}

/// The instants one frame passed through the encoder, kept as plain values and only reported later.
#[derive(Clone, Copy)]
pub(crate) struct EncodeTiming {
    /// Just before a slot was asked for.
    pub before_slot: Instant,
    /// A slot was in hand.
    pub slot_taken: Instant,
    /// The encode call returned: the frame is in the encoder.
    pub submitted: Instant,
    /// The output thread got to the frame, before it waited for completion.
    pub wait_at: Instant,
    /// The wait for the completion event returned, before the bitstream was touched.
    pub completed: Instant,
    /// The bitstream was copied out and unlocked.
    pub done: Instant,
    /// How many times the lock answered `NV_ENC_ERR_LOCK_BUSY` and was tried again.
    pub lock_retries: u32,
}

/// Tries of [`nearest_taken`]: the rate it finds is within a 32nd of the way from the limit.
const NEAREST_TRIES: u32 = 5;

/// After an encoder running at `current` kb/s refused `asked`: takes it as near to `asked` as it
/// goes, and returns the last rate it took. `None` if it took none, so it still runs at `current`.
///
/// A refused change leaves the old rate, which after a collapse of the bandwidth estimate can be a
/// hundredth of what the link carries again.
pub(crate) fn nearest_taken(
    current: u32,
    asked: u32,
    mut take: impl FnMut(u32) -> bool,
) -> Option<u32> {
    let (mut taken, mut refused) = (current, asked);
    for _ in 0..NEAREST_TRIES {
        let middle = taken.midpoint(refused);
        if middle == taken || middle == refused {
            break;
        }
        if take(middle) {
            taken = middle;
        } else {
            refused = middle;
        }
    }
    (taken != current).then_some(taken)
}

/// What the output thread hands on for each frame.
pub(crate) type Finished<M> = std::result::Result<Encoded<M>, (M, CaptureError)>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_refused_rate_is_replaced_by_the_nearest_the_encoder_takes() {
        // The user's case: 500 kb/s after a collapse, then a target HEVC has no level for.
        let taken = nearest_taken(500, 86_790, |k| k <= 44_000).unwrap();
        assert!((40_000..=44_000).contains(&taken), "{taken}");
        // A cut goes as low as it can.
        let taken = nearest_taken(20_000, 1_000, |k| k >= 5_000).unwrap();
        assert!((5_000..=5_600).contains(&taken), "{taken}");
    }

    #[test]
    fn an_encoder_that_takes_nothing_keeps_its_rate() {
        let mut tries = 0;
        let none = nearest_taken(500, 40_000, |_| {
            tries += 1;
            false
        });
        assert_eq!((none, tries), (None, NEAREST_TRIES));
        for asked in [500, 501] {
            assert_eq!(
                nearest_taken(500, asked, |_| panic!("nothing between")),
                None
            );
        }
    }
}
