use super::{LCodec, RCodec, ThuboCodec, WCodec};
use crate::buffers::{
    reader::{DidntRead, Reader},
    writer::{DidntWrite, Writer},
};

const VLE_LEN_MAX: usize = vle_len(u64::MAX);

#[inline(always)]
pub(crate) const fn vle_len(x: u64) -> usize {
    let bits = (u64::BITS - (x | 1).leading_zeros()) as usize;
    let len = bits.div_ceil(7);
    if len > 9 { 9 } else { len }
}

impl LCodec<u64> for ThuboCodec {
    fn w_len(self, x: u64) -> usize {
        vle_len(x)
    }
}

impl LCodec<usize> for ThuboCodec {
    fn w_len(self, x: usize) -> usize {
        self.w_len(x as u64)
    }
}

impl LCodec<u32> for ThuboCodec {
    fn w_len(self, x: u32) -> usize {
        self.w_len(x as u64)
    }
}

impl LCodec<u16> for ThuboCodec {
    fn w_len(self, x: u16) -> usize {
        self.w_len(x as u64)
    }
}

impl LCodec<u8> for ThuboCodec {
    fn w_len(self, _: u8) -> usize {
        1
    }
}

// u8
impl<W> WCodec<u8, &mut W> for ThuboCodec
where
    W: Writer,
{
    type Output = Result<(), DidntWrite>;

    fn write(self, writer: &mut W, x: u8) -> Self::Output {
        writer.write_u8(x)
    }
}

impl<R> RCodec<u8, &mut R> for ThuboCodec
where
    R: Reader,
{
    type Error = DidntRead;

    fn read(self, reader: &mut R) -> Result<u8, Self::Error> {
        reader.read_u8()
    }
}

// u64
impl<W> WCodec<u64, &mut W> for ThuboCodec
where
    W: Writer,
{
    type Output = Result<(), DidntWrite>;

    #[inline(always)]
    fn write(self, writer: &mut W, mut x: u64) -> Self::Output {
        if x < (1 << 7) {
            return writer.write_u8(x as u8);
        }

        let len = self.w_len(x);
        let write = move |buffer: &mut [u8]| {
            for (written, slot) in buffer.iter_mut().take(VLE_LEN_MAX - 1).enumerate() {
                if x < 0x80 {
                    *slot = x as u8;
                    return written + 1;
                }
                *slot = (x as u8) | 0x80;
                x >>= 7;
            }
            buffer[VLE_LEN_MAX - 1] = x as u8;
            VLE_LEN_MAX
        };
        // SAFETY: `write` writes exactly `len` bytes into `buffer`.
        unsafe { writer.with_slot(len, write)? };
        Ok(())
    }
}

impl<R> RCodec<u64, &mut R> for ThuboCodec
where
    R: Reader,
{
    type Error = DidntRead;

    #[inline(always)]
    fn read(self, reader: &mut R) -> Result<u64, Self::Error> {
        let b = reader.read_u8()?;
        if b < 0x80 {
            return Ok(b as u64);
        }

        let mut v = (b & 0x7f) as u64;
        for shift in (7..7 * (VLE_LEN_MAX - 1)).step_by(7) {
            let b = reader.read_u8()?;
            if b < 0x80 {
                return Ok(v | ((b as u64) << shift));
            }
            v |= ((b & 0x7f) as u64) << shift;
        }
        let b = reader.read_u8()?;
        Ok(v | ((b as u64) << (7 * (VLE_LEN_MAX - 1))))
    }
}

// Derive impls
macro_rules! uint_impl {
    ($uint:ty) => {
        impl<W> WCodec<$uint, &mut W> for ThuboCodec
        where
            W: Writer,
        {
            type Output = Result<(), DidntWrite>;

            fn write(self, writer: &mut W, x: $uint) -> Self::Output {
                self.write(writer, x as u64)
            }
        }

        impl<R> RCodec<$uint, &mut R> for ThuboCodec
        where
            R: Reader,
        {
            type Error = DidntRead;

            fn read(self, reader: &mut R) -> Result<$uint, Self::Error> {
                let x: u64 = self.read(reader)?;
                Ok(x as $uint)
            }
        }
    };
}

uint_impl!(u16);
uint_impl!(u32);
uint_impl!(usize);

macro_rules! uint_ref_impl {
    ($uint:ty) => {
        impl<W> WCodec<&$uint, &mut W> for ThuboCodec
        where
            W: Writer,
        {
            type Output = Result<(), DidntWrite>;

            fn write(self, writer: &mut W, x: &$uint) -> Self::Output {
                self.write(writer, *x)
            }
        }
    };
}

uint_ref_impl!(u8);
uint_ref_impl!(u16);
uint_ref_impl!(u32);
uint_ref_impl!(u64);
uint_ref_impl!(usize);
