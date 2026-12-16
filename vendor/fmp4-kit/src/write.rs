use crate::Error;

/// Internal monomorphised output primitives. Callers preflight the complete size.
pub(crate) trait Output {
    fn put(&mut self, bytes: &[u8]);

    #[inline]
    fn u16(&mut self, n: u16) {
        self.put(&n.to_be_bytes());
    }
    #[inline]
    fn u32(&mut self, n: u32) {
        self.put(&n.to_be_bytes());
    }
    #[inline]
    fn u64(&mut self, n: u64) {
        self.put(&n.to_be_bytes());
    }
    #[inline]
    fn atom(&mut self, kind: &[u8; 4], size: u32) {
        self.u32(size);
        self.put(kind);
    }
}

pub(crate) struct Buffer<'a> {
    bytes: &'a mut [u8],
    pos: usize,
}

impl<'a> Buffer<'a> {
    pub(crate) fn new(bytes: &'a mut [u8], required: usize) -> Result<Self, Error> {
        let bytes = bytes
            .get_mut(..required)
            .ok_or(Error::Capacity { required })?;
        Ok(Self { bytes, pos: 0 })
    }

    pub(crate) fn finish(self) -> &'a [u8] {
        debug_assert_eq!(self.pos, self.bytes.len());
        self.bytes
    }
}

impl Output for Buffer<'_> {
    #[inline]
    fn put(&mut self, bytes: &[u8]) {
        let end = self.pos + bytes.len();
        self.bytes[self.pos..end].copy_from_slice(bytes);
        self.pos = end;
    }
}

#[cfg(feature = "alloc")]
impl Output for alloc::vec::Vec<u8> {
    #[inline]
    fn put(&mut self, bytes: &[u8]) {
        self.extend_from_slice(bytes);
    }
}
