use super::{Error, Fragment, Sample, Track, TrackRun};

/// Remaining slices of one MP4 fragment, starting with the header.
///
/// Keep this cursor across short writes. It borrows the header and encoded
/// samples and does not own a socket, allocator or I/O runtime.
#[derive(Clone, Debug)]
pub struct Parts<'a> {
    first: &'a [u8],
    samples: &'a [Sample<'a>],
    runs: &'a [TrackRun<'a>],
    last: &'a [u8],
    remaining: usize,
}

impl<'a> Parts<'a> {
    /// Total number of bytes still to send.
    pub fn remaining(&self) -> usize {
        self.remaining
    }

    /// Borrow non-empty buffers in wire order without changing the cursor.
    /// Take only as many as the destination can accept in one call.
    pub fn chunks(&self) -> impl Iterator<Item = &'a [u8]> + '_ {
        core::iter::once(self.first)
            .chain(self.samples.iter().map(|s| s.data))
            .chain(self.runs.iter().flat_map(|r| r.samples).map(|s| s.data))
            .chain(core::iter::once(self.last))
            .filter(|s| !s.is_empty())
    }

    /// Consume exactly the bytes accepted by the destination. Zero is a no-op.
    /// Excess progress returns an error and leaves the cursor untouched.
    pub fn advance(&mut self, mut count: usize) -> Result<(), Error> {
        if count > self.remaining {
            return Err(Error::Progress);
        }
        if count == self.remaining {
            self.remaining = 0;
            self.first = &[];
            self.samples = &[];
            self.runs = &[];
            self.last = &[];
            return Ok(());
        }
        self.remaining -= count;
        while count > self.first.len() {
            count -= self.first.len();
            while self.samples.is_empty() && !self.runs.is_empty() {
                self.samples = self.runs[0].samples;
                self.runs = &self.runs[1..];
            }
            if let Some((next, rest)) = self.samples.split_first() {
                self.first = next.data;
                self.samples = rest;
            } else {
                // The checked remaining length guarantees a packed audio tail.
                self.first = core::mem::take(&mut self.last);
                debug_assert!(!self.first.is_empty());
            }
        }
        self.first = &self.first[count..];
        Ok(())
    }
}

impl<'a> Fragment<'a> {
    /// Write only the header and borrow the original media in send order.
    ///
    /// ```
    /// # use sapflow_hls::fmp4_kit::{Fragment, AudioMode, Sample, TrackRun, Track};
    /// # let samples = [Sample { data: &[1, 2, 3], sync: true, duration: 1024, cts: 0 }];
    /// # let runs = [TrackRun { track: Track::Audio, base_time: 0, samples: &samples }];
    /// # let fragment = Fragment::new(1, &runs, AudioMode::Standard)?;
    /// let mut header = [0; 512];
    /// let mut pending = fragment.parts(&mut header)?;
    /// // The receiver accepted the header and one byte of the first sample.
    /// pending.advance(fragment.header_len() + 1)?;
    /// assert_eq!(pending.chunks().next(), Some(&[2, 3][..]));
    /// # Ok::<(), sapflow_hls::fmp4_kit::Error>(())
    /// ```
    pub fn parts<'b>(&self, header: &'b mut [u8]) -> Result<Parts<'b>, Error>
    where
        'a: 'b,
    {
        Ok(Parts {
            first: self.write_header(header)?,
            samples: &[],
            runs: self.runs,
            last: &[],
            remaining: self.encoded_len(),
        })
    }

    /// Combine small AAC samples while keeping all video samples borrowed.
    ///
    /// Supply [`Self::packed_audio_len`] bytes. Audio before video shares the
    /// header slice. Audio after video forms one trailing slice. Track order,
    /// sample boundaries in the MP4 header and the wire bytes are unchanged.
    /// Prefer [`Self::parts`] if the sink handles many small buffers efficiently.
    ///
    /// ```
    /// # use sapflow_hls::fmp4_kit::{AudioMode, Fragment, Sample, Track, TrackRun};
    /// let aac = [Sample { data: &[1, 2], duration: 1024, sync: true, cts: 0 }; 10];
    /// let avc = [Sample { data: &[3, 4], duration: 3000, sync: true, cts: 0 }; 6];
    /// let runs = [
    ///     TrackRun { track: Track::Video, base_time: 0, samples: &avc },
    ///     TrackRun { track: Track::Audio, base_time: 0, samples: &aac },
    /// ];
    /// let part = Fragment::new(1, &runs, AudioMode::Standard)?;
    /// let mut scratch = [0; 512];
    /// let pending = part.parts_with_packed_audio(&mut scratch)?;
    /// assert_eq!(pending.chunks().count(), 8); // header, six AVC samples, AAC
    /// assert_eq!(pending.remaining(), part.encoded_len());
    /// # Ok::<(), sapflow_hls::fmp4_kit::Error>(())
    /// ```
    pub fn parts_with_packed_audio<'b>(&self, scratch: &'b mut [u8]) -> Result<Parts<'b>, Error>
    where
        'a: 'b,
    {
        let required = self.packed_audio_len();
        let scratch = scratch
            .get_mut(..required)
            .ok_or(Error::Capacity { required })?;
        self.write_header(scratch)?;
        let mut video = &[][..];
        let mut at = self.header_len();
        let mut split = required;
        for run in self.runs {
            match run.track {
                Track::Video if !run.samples.is_empty() => {
                    video = run.samples;
                    split = at;
                }
                Track::Audio => {
                    for sample in run.samples {
                        let end = at + sample.data.len();
                        scratch[at..end].copy_from_slice(sample.data);
                        at = end;
                    }
                }
                _ => {}
            }
        }
        debug_assert_eq!(at, required);
        let (first, last) = scratch.split_at(split);
        Ok(Parts {
            first,
            samples: video,
            runs: &[],
            last,
            remaining: self.encoded_len(),
        })
    }
}
