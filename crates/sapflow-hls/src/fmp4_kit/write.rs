use super::Error;

#[inline]
pub(crate) fn reserve_slice(dst: &mut [u8], required: usize) -> Result<&mut [u8], Error> {
    dst.get_mut(..required).ok_or(Error::Capacity { required })
}

/// Exact-length slice cursor for preflighted output.
pub(crate) struct Cursor<'a>(&'a mut [u8]);

impl<'a> Cursor<'a> {
    #[inline]
    pub(crate) fn new(bytes: &'a mut [u8]) -> Self {
        Self(bytes)
    }

    #[inline]
    pub(crate) fn take(&mut self, n: usize) -> &'a mut [u8] {
        self.0.split_off_mut(..n).unwrap()
    }

    #[inline]
    pub(crate) fn take_array<const N: usize>(&mut self) -> &'a mut [u8; N] {
        let (head, tail) = core::mem::take(&mut self.0)
            .split_first_chunk_mut::<N>()
            .unwrap();
        self.0 = tail;
        head
    }

    #[inline]
    pub(crate) fn put(&mut self, bytes: &[u8]) {
        self.take(bytes.len()).copy_from_slice(bytes);
    }

    #[inline]
    pub(crate) fn put_array<const N: usize>(&mut self, bytes: &[u8; N]) {
        *self.take_array::<N>() = *bytes;
    }

    #[inline]
    pub(crate) fn finish(self) {
        debug_assert!(self.0.is_empty());
    }
}
