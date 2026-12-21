use super::{Error, Fragment, Sample, Track, TrackRun, write::reserve_slice};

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

#[derive(Clone)]
struct Chunks<'a> {
    first: &'a [u8],
    samples: &'a [Sample<'a>],
    runs: &'a [TrackRun<'a>],
    last: &'a [u8],
}

impl<'a> Iterator for Chunks<'a> {
    type Item = &'a [u8];

    #[inline]
    fn next(&mut self) -> Option<&'a [u8]> {
        if !self.first.is_empty() {
            return Some(core::mem::take(&mut self.first));
        }
        loop {
            if let Some((sample, rest)) = self.samples.split_first() {
                self.samples = rest;
                if !sample.data.is_empty() {
                    return Some(sample.data);
                }
                continue;
            }
            if let Some((run, rest)) = self.runs.split_first() {
                self.runs = rest;
                self.samples = run.samples;
                continue;
            }
            if !self.last.is_empty() {
                return Some(core::mem::take(&mut self.last));
            }
            return None;
        }
    }

    #[inline]
    fn fold<B, F>(self, mut init: B, mut f: F) -> B
    where
        F: FnMut(B, Self::Item) -> B,
    {
        if !self.first.is_empty() {
            init = f(init, self.first);
        }
        for sample in self.samples {
            if !sample.data.is_empty() {
                init = f(init, sample.data);
            }
        }
        for run in self.runs {
            for sample in run.samples {
                if !sample.data.is_empty() {
                    init = f(init, sample.data);
                }
            }
        }
        if !self.last.is_empty() {
            init = f(init, self.last);
        }
        init
    }
}

impl<'a> Parts<'a> {
    /// Total number of bytes still to send.
    #[inline]
    pub fn remaining(&self) -> usize {
        self.remaining
    }

    /// Borrow non-empty buffers in wire order without changing the cursor.
    /// Take only as many as the destination can accept in one call.
    #[inline]
    pub fn chunks(&self) -> impl Iterator<Item = &'a [u8]> + '_ {
        Chunks {
            first: self.first,
            samples: self.samples,
            runs: self.runs,
            last: self.last,
        }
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
        let mut first = self.first;
        if count <= first.len() {
            self.first = &first[count..];
            return Ok(());
        }
        let mut samples = self.samples;
        let mut runs = self.runs;
        let mut last = self.last;
        loop {
            count -= first.len();
            while samples.is_empty() {
                let Some((run, rest)) = runs.split_first() else {
                    break;
                };
                samples = run.samples;
                runs = rest;
            }
            if let Some((next, rest)) = samples.split_first() {
                first = next.data;
                samples = rest;
            } else {
                // The checked remaining length guarantees a packed audio tail.
                first = core::mem::take(&mut last);
                debug_assert!(!first.is_empty());
            }
            if count <= first.len() {
                break;
            }
        }
        self.first = &first[count..];
        self.samples = samples;
        self.runs = runs;
        self.last = last;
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
        let first = self.write_header(header)?;
        let (samples, runs) = match self.runs.split_first() {
            Some((run, rest)) => (run.samples, rest),
            None => (&[][..], &[][..]),
        };
        Ok(Parts {
            first,
            samples,
            runs,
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
        let header_len = self.header_len();
        let scratch = reserve_slice(scratch, required)?;
        let (header_dst, mut audio_dst) = scratch.split_at_mut(header_len);
        self.write_header_exact(header_dst);
        let mut video = &[][..];
        let mut video_before_audio = false;
        let mut saw_audio = false;
        for run in self.runs {
            match run.track {
                Track::Video if !run.samples.is_empty() => {
                    video = run.samples;
                    video_before_audio = !saw_audio;
                }
                Track::Audio => {
                    if !run.samples.is_empty() {
                        saw_audio = true;
                        for sample in run.samples {
                            let slot = audio_dst.split_off_mut(..sample.data.len()).unwrap();
                            slot.copy_from_slice(sample.data);
                        }
                    }
                }
                _ => {}
            }
        }
        debug_assert!(audio_dst.is_empty());
        let (first, last) = if video_before_audio {
            scratch.split_at(header_len)
        } else {
            (&*scratch, &[][..])
        };
        Ok(Parts {
            first,
            samples: video,
            runs: &[],
            last,
            remaining: self.encoded_len(),
        })
    }
}
