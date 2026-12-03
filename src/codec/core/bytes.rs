use super::{LCodec, RCodec, ThuboCodec, WCodec};
use crate::buffers::{
    Bytes,
    reader::{DidntRead, Reader},
    writer::{DidntWrite, Writer},
};

impl<W> WCodec<&Bytes, &mut W> for ThuboCodec
where
    W: Writer,
{
    type Output = Result<(), DidntWrite>;

    #[inline(always)]
    fn write(self, writer: &mut W, x: &Bytes) -> Self::Output {
        if let Some(chunk) = x.as_single_chunk() {
            let slice = chunk.as_slice();
            let len = slice.len();
            if writer.remaining() < self.w_len(len) + len {
                return Err(DidntWrite);
            }
            self.write(&mut *writer, len)?;
            return writer.write_exact(slice);
        }

        let len = x.len();
        if writer.remaining() < self.w_len(len) + len {
            return Err(DidntWrite);
        }
        self.write(&mut *writer, len)?;
        for s in x.chunks() {
            writer.write_chunk(s)?;
        }
        Ok(())
    }
}

impl<R> RCodec<Bytes, &mut R> for ThuboCodec
where
    R: Reader,
{
    type Error = DidntRead;

    #[inline(always)]
    fn read(self, reader: &mut R) -> Result<Bytes, Self::Error> {
        let len: usize = self.read(&mut *reader)?;
        if len == 0 {
            return Ok(Bytes::new());
        }

        // Fast path: the payload lies within the reader's current contiguous
        // chunk. A single zero-copy view avoids the per-chunk iterator and
        // buffer-list push for the overwhelmingly common case.
        if let Ok(chunk) = reader.read_chunk_contiguous(len) {
            return Ok(Bytes::single(chunk));
        }

        let mut bytes = Bytes::new();
        reader.read_chunks(len, |s| bytes.push(s))?;
        Ok(bytes)
    }
}

impl LCodec<&Bytes> for ThuboCodec {
    fn w_len(self, message: &Bytes) -> usize {
        self.w_len(message.len()) + message.len()
    }
}
