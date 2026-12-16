#![forbid(unsafe_code)]
//! CPU layout and packed pixel conversions for Metal staging buffers.

pub mod bc;
pub mod pixel;

/// Layout shared by display capture and Metal conversion. A scanout
/// surface uses the programmed block height even for very short pictures.
/// Mipmapped textures use the separate level-dependent calculation.
pub fn scanout_layout(width: u32, height: u32, gob_y: usize) -> Result<Layout> {
    let mut tex = Texture::new(width as usize, height as usize, 4);
    tex.gob_y = gob_y;
    tex.pitched(mul(width as usize, 4)?)
}

#[cfg(test)]
mod tests;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    Invalid,
    Overflow,
    Bounds,
    Short { needed: usize, actual: usize },
    Allocation,
}

use Error::*;

pub type Result<T> = std::result::Result<T, Error>;

fn mul(a: usize, b: usize) -> Result<usize> {
    a.checked_mul(b).ok_or(Overflow)
}

fn add(a: usize, b: usize) -> Result<usize> {
    a.checked_add(b).ok_or(Overflow)
}

fn align(n: usize, unit: usize) -> Result<usize> {
    mul(n.div_ceil(unit), unit)
}

fn require(actual: usize, needed: usize) -> Result<()> {
    if actual < needed {
        Err(Short { needed, actual })
    } else {
        Ok(())
    }
}

fn zeros(len: usize) -> Result<Vec<u8>> {
    if len > i32::MAX as usize {
        return Err(Overflow);
    }

    let mut v = Vec::new();
    v.try_reserve_exact(len).map_err(|_| Allocation)?;
    v.resize(len, 0);
    Ok(v)
}

#[derive(Clone, Copy, Debug)]
pub struct Texture {
    pub width: usize,
    pub height: usize,
    pub depth: usize,
    pub levels: usize,
    pub layers: usize,
    pub block_width: usize,
    pub block_height: usize,
    pub bpp: usize,
    pub gob_y: usize,
    pub gob_z: usize,
    pub tile_x: usize,
    pub gpu_layer_size: usize,
}

impl Texture {
    pub fn new(width: usize, height: usize, bpp: usize) -> Self {
        Self {
            width,
            height,
            bpp,
            depth: 1,
            levels: 1,
            layers: 1,
            block_width: 1,
            block_height: 1,
            gob_y: 1,
            gob_z: 1,
            tile_x: 1,
            gpu_layer_size: 0,
        }
    }

    fn validate(self) -> Result<()> {
        if [
            self.width,
            self.height,
            self.depth,
            self.layers,
            self.block_width,
            self.block_height,
            self.levels,
        ]
        .contains(&0)
            || self.levels > 32
            || !matches!(self.bpp, 1 | 2 | 4 | 8 | 12 | 16)
            || ![self.gob_y, self.gob_z, self.tile_x]
                .iter()
                .all(|v| v.is_power_of_two())
        {
            return Err(Invalid);
        }

        mul(mul(mul(512, self.gob_y)?, self.gob_z)?, self.tile_x)?;

        Ok(())
    }

    pub fn layout(self) -> Result<Layout> {
        self.slices(self.depth)
    }

    /// Transfer the first count slices, halving count at each mip.
    pub fn slices(self, count: usize) -> Result<Layout> {
        self.build(count, None)
    }

    /// Single 2D surface with explicit host pitch and fixed GOB height.
    pub fn pitched(self, stride: usize) -> Result<Layout> {
        if (self.depth, self.layers, self.levels, self.gob_z) != (1, 1, 1, 1) {
            return Err(Invalid);
        }

        self.build(1, Some(stride))
    }

    fn build(self, count: usize, pitch: Option<usize>) -> Result<Layout> {
        self.validate()?;

        if count == 0 || count > self.depth {
            return Err(Invalid);
        }

        let mut levels = Vec::new();

        levels
            .try_reserve_exact(self.levels)
            .map_err(|_| Allocation)?;

        let (mut guest, mut host, mut full) = (0, 0, 0);
        let (mut gy, mut gz) = (self.gob_y, self.gob_z);

        for i in 0..self.levels {
            let w = (self.width >> i).max(1).div_ceil(self.block_width);
            let h = (self.height >> i).max(1).div_ceil(self.block_height);
            let d = (self.depth >> i).max(1);
            let slices = (count >> i).max(1);

            if pitch.is_none() {
                while gy > 1 && h <= gy * 4 {
                    gy /= 2;
                }

                if i > 0 && gz > 1 && d <= gz / 2 {
                    gz /= 2;
                }
            }

            let tile =
                if d < self.gob_z || w <= (64 / self.bpp) * self.tile_x || h <= self.gob_y * 8 {
                    1
                } else {
                    self.tile_x
                };

            let row = mul(w, self.bpp)?;
            let stride = pitch.unwrap_or(align(row, 4)?);

            if stride < row {
                return Err(Invalid);
            }

            let cols = align(row.div_ceil(64), tile)?;
            let rob = mul(cols, 512 * gy * gz)?;
            let group = mul(h.div_ceil(8 * gy), rob)?;
            let padded = mul(d.div_ceil(gz), group)?;
            let mut size = padded;

            if i + 1 == self.levels && !d.is_multiple_of(gz) {
                size -= (gz - d % gz) * gy * 512;
            }

            levels.push(Mip {
                w,
                h,
                d,
                slices,
                gy,
                gz,
                row,
                stride,
                rob,
                group,
                offset: guest,
                linear: host,
                size,
                bpp: self.bpp,
            });

            full = add(full, padded)?;
            guest = add(guest, size)?;

            host = add(host, mul(mul(mul(stride, h)?, slices)?, self.layers)?)?;
        }

        let mut layer = full;

        if self.layers > 1 {
            let unit = if self.tile_x == 1 {
                let mut z = self.gob_z;

                while z > 1 && self.depth <= z / 2 {
                    z /= 2;
                }

                512 * levels[0].gy * z
            } else {
                512 * self.gob_y * self.gob_z * self.tile_x
            };

            let last = align(full, unit)?;

            layer = last.max(self.gpu_layer_size);
            guest = add(mul(self.layers - 1, layer)?, last)?;
        }

        if guest.max(host) > isize::MAX as usize {
            return Err(Overflow);
        }

        Ok(Layout {
            levels,
            layer,
            guest,
            host,
            layers: self.layers,
        })
    }
}

#[derive(Debug)]
pub struct Mip {
    w: usize,
    h: usize,
    d: usize,
    slices: usize,
    gy: usize,
    gz: usize,
    row: usize,
    stride: usize,
    rob: usize,
    group: usize,
    offset: usize,
    linear: usize,
    size: usize,
    bpp: usize,
}

impl Mip {
    pub fn blocks(&self) -> (usize, usize, usize) {
        (self.w, self.h, self.d)
    }

    pub fn gobs(&self) -> (usize, usize) {
        (self.gy, self.gz)
    }

    pub fn stride(&self) -> usize {
        self.stride
    }

    pub fn slice_size(&self) -> usize {
        self.group.min(self.size)
    }

    pub fn level_size(&self) -> usize {
        self.size
    }

    pub fn aligned_blocks(&self) -> (usize, usize, usize) {
        (
            self.rob / (512 * self.gy * self.gz) * 64 / self.bpp,
            self.group / self.rob * 8 * self.gy,
            self.d.div_ceil(self.gz) * self.gz,
        )
    }

    pub fn matches(&self, other: &Self) -> bool {
        (self.rob, self.group, self.bpp, self.gobs())
            == (other.rob, other.group, other.bpp, other.gobs())
    }

    // Coordinates are bounded by the checked padded volume.
    // The five intra-GOB fields occupy disjoint bits of a 512-byte GOB.
    fn at(&self, x: usize, y: usize, z: usize) -> usize {
        z / self.gz * self.group
            + y / 8 / self.gy * self.rob
            + x / 64 * 512 * self.gy * self.gz
            + (z % self.gz * self.gy + y / 8 % self.gy) * 512
            + ((x & 32) << 3)
            + ((y & 6) << 5)
            + ((x & 16) << 1)
            + ((y & 1) << 4)
            + (x & 15)
    }

    /// Relative byte address within this mip. X is measured in bytes.
    pub fn byte_offset(&self, x: usize, y: usize, z: usize) -> Result<usize> {
        if x >= self.row || y >= self.h || z >= self.d {
            return Err(Bounds);
        }

        Ok(self.at(x, y, z))
    }

    pub fn offset(&self, x: usize, y: usize, z: usize) -> Result<usize> {
        self.byte_offset(mul(x, self.bpp)?, y, z)
    }

    pub fn rectangle(
        &self,
        x: usize,
        y: usize,
        z: usize,
        w: usize,
        h: usize,
    ) -> Result<std::ops::Range<usize>> {
        if w == 0 || h == 0 {
            return Err(Invalid);
        }

        let start = self.offset(x, y, z)?;

        let last = self.byte_offset(mul(add(x, w)?, self.bpp)? - 1, add(y, h)? - 1, z)?;

        Ok(start..last + 1)
    }
}

#[derive(Debug)]
pub struct Layout {
    levels: Vec<Mip>,
    layer: usize,
    guest: usize,
    host: usize,
    layers: usize,
}

impl Layout {
    pub fn guest_size(&self) -> usize {
        self.guest
    }

    pub fn host_size(&self) -> usize {
        self.host
    }

    pub fn layer_size(&self) -> usize {
        self.layer
    }

    pub fn mip(&self, level: usize) -> Result<&Mip> {
        self.levels.get(level).ok_or(Bounds)
    }

    /// Guest and host base addresses of a transferred subresource.
    pub fn bases(&self, level: usize, layer: usize, z: usize) -> Result<(usize, usize)> {
        let m = self.mip(level)?;

        if layer >= self.layers || z >= m.slices {
            return Err(Bounds);
        }

        Ok((
            layer * self.layer + m.offset + m.at(0, 0, z),
            m.linear + (layer * m.slices + z) * m.h * m.stride,
        ))
    }

    pub fn regions(&self) -> impl Iterator<Item = std::ops::Range<usize>> + '_ {
        (0..self.layers).flat_map(move |l| {
            self.levels.iter().map(move |m| {
                let start = l * self.layer + m.offset;
                start..start + m.size
            })
        })
    }

    /// Resolve an exact guest slice start to (level, layer, z).
    pub fn find_view(&self, address: usize) -> Option<(usize, usize, usize)> {
        if address >= self.guest {
            return None;
        }

        let layer = address / self.layer;
        let local = address % self.layer;

        let level = self
            .levels
            .partition_point(|m| m.offset <= local)
            .checked_sub(1)?;

        let m = self.levels.get(level)?;
        let delta = local - m.offset;

        if delta >= m.size {
            return None;
        }

        let z = delta / m.group * m.gz + delta % m.group / (512 * m.gy);

        (z < m.d && m.at(0, 0, z) == delta).then_some((level, layer, z))
    }

    // Each run stays within a contiguous 16-byte lane, even for RGB32.
    // Products are bounded by the validated host and guest extents.
    fn runs(&self, mut copy: impl FnMut(usize, usize, usize)) {
        for m in &self.levels {
            let mut host = m.linear;

            for layer in 0..self.layers {
                let base = layer * self.layer + m.offset;

                for z in 0..m.slices {
                    for y in 0..m.h {
                        for x in (0..m.row).step_by(16) {
                            copy(base + m.at(x, y, z), host + x, (m.row - x).min(16));
                        }

                        host += m.stride;
                    }
                }
            }
        }
    }

    pub fn swizzle_into(&self, src: &[u8], dst: &mut [u8]) -> Result<()> {
        require(src.len(), self.host)?;
        require(dst.len(), self.guest)?;

        self.runs(|g, h, n| {
            dst[g..g + n].copy_from_slice(&src[h..h + n]);
        });

        Ok(())
    }

    pub fn unswizzle_into(&self, src: &[u8], dst: &mut [u8]) -> Result<()> {
        require(src.len(), self.guest)?;
        require(dst.len(), self.host)?;

        self.runs(|g, h, n| {
            dst[h..h + n].copy_from_slice(&src[g..g + n]);
        });

        Ok(())
    }

    pub fn swizzle(&self, src: &[u8]) -> Result<Vec<u8>> {
        require(src.len(), self.host)?;

        let mut out = zeros(self.guest)?;
        self.swizzle_into(src, &mut out)?;

        Ok(out)
    }

    pub fn unswizzle(&self, src: &[u8]) -> Result<Vec<u8>> {
        require(src.len(), self.guest)?;

        let mut out = zeros(self.host)?;
        self.unswizzle_into(src, &mut out)?;

        Ok(out)
    }
}

/// Copy rows between independent linear pitches. Padding is preserved.
pub fn copy_rows(
    src: &[u8],
    input: usize,
    dst: &mut [u8],
    output: usize,
    bytes: usize,
    rows: usize,
) -> Result<()> {
    if bytes == 0 || rows == 0 || bytes > input.min(output) {
        return Err(Invalid);
    }

    require(src.len(), add(mul(rows - 1, input)?, bytes)?)?;
    require(dst.len(), add(mul(rows - 1, output)?, bytes)?)?;

    for (s, d) in src.chunks(input).zip(dst.chunks_mut(output)).take(rows) {
        d[..bytes].copy_from_slice(&s[..bytes]);
    }

    Ok(())
}

impl Texture {
    /// Active row bytes, host pitch, block rows and aligned block width.
    pub fn linear_info(self) -> Result<(usize, usize, usize, usize)> {
        self.validate()?;

        let w = self.width.div_ceil(self.block_width);
        let row = mul(w, self.bpp)?;

        Ok((
            row,
            align(row, 4)?,
            self.height.div_ceil(self.block_height),
            align(w, 32 / self.bpp)?,
        ))
    }

    pub fn linear_size(self, stride: usize) -> Result<usize> {
        let (row, _, rows, _) = self.linear_info()?;

        if stride < row {
            return Err(Invalid);
        }

        mul(rows, stride)
    }

    pub fn from_strided(self, src: &[u8], stride: usize, line: usize) -> Result<Vec<u8>> {
        let (_, host, rows, _) = self.linear_info()?;

        repack(src, stride, host, line.min(host), rows)
    }

    pub fn to_strided(self, src: &[u8], stride: usize) -> Result<Vec<u8>> {
        let (row, host, rows, _) = self.linear_info()?;

        repack(
            src,
            host,
            stride,
            if stride == host { host } else { row },
            rows,
        )
    }
}

fn repack(src: &[u8], input: usize, output: usize, line: usize, rows: usize) -> Result<Vec<u8>> {
    if line == 0 || line > input.min(output) {
        return Err(Invalid);
    }

    require(src.len(), add(mul(rows - 1, input)?, line)?)?;

    let mut dst = zeros(mul(output, rows)?)?;

    copy_rows(src, input, &mut dst, output, line, rows)?;

    Ok(dst)
}

/// Signed byte displacement from the first row, including bottom-up images.
pub fn linear_offset(x: usize, y: usize, stride: isize, bpp: usize) -> Result<isize> {
    if stride == 0 || !matches!(bpp, 1 | 2 | 4 | 8 | 12 | 16) {
        return Err(Invalid);
    }

    let byte = mul(x, bpp)?;

    if add(byte, bpp)? > stride.unsigned_abs() {
        return Err(Bounds);
    }

    let row = isize::try_from(y).map_err(|_| Overflow)?;

    row.checked_mul(stride)
        .and_then(|v| v.checked_add(byte as isize))
        .ok_or(Overflow)
}
