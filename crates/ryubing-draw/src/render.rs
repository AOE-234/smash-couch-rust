//! The CPU side of a draw. Validate and stage each guest read before issuing
//! work. Only a successful draw can publish pixels to the guest address space.
use super::{
    Draw, MAX_OUTPUT_VERTICES, Vertex,
    bindings::{Bindings, Image, ImageCache},
};
use ryubing_color::ColorTarget;
pub use ryubing_color::{blend, viewport};
use ryubing_dma::{Access, GuestMemory};
use ryubing_shader_msl::Program;
pub use ryubing_shader_msl::{MAX_PROGRAM_BYTES, MAX_STAGE_WORDS, Stage};
use std::collections::VecDeque;

const MAX_TARGET: usize = 32 * 1024 * 1024;
const PROGRAM_LIMIT: usize = 16;
pub type Result<T> = std::result::Result<T, &'static str>;

/// A narrow renderer interface. The host sees no guest pointers or filenames.
/// Vertices have already been expanded to an ordered triangle list.
pub trait Backend {
    fn triangles(&mut self, pass: &Pass<'_>, pixels: &mut [u8]) -> Result<()>;
}

pub struct Pass<'a> {
    target: ColorTarget,
    program: &'a Program,
    vertices: Vec<Vertex>,
    image: Option<Image>,
    vertex_words: Vec<u32>,
    fragment_words: Vec<u32>,
}
impl Pass<'_> {
    pub fn words(&self, stage: Stage) -> &[u32] {
        match stage {
            Stage::Vertex => &self.vertex_words,
            Stage::Fragment => &self.fragment_words,
        }
    }
    pub fn image(&self) -> Option<&Image> {
        self.image.as_ref()
    }
    pub fn program(&self) -> &Program {
        self.program
    }
    pub fn vertices(&self) -> &[Vertex] {
        &self.vertices
    }
    pub fn extent(&self) -> [u32; 2] {
        [self.target.width, self.target.height]
    }
    pub fn scissor(&self) -> [u32; 4] {
        self.target.scissor
    }
    pub fn bgra(&self) -> bool {
        self.target.bgra
    }
    pub fn viewport(&self) -> viewport::Viewport {
        self.target.viewport
    }
    pub fn blend(&self) -> blend::Blend {
        self.target.blend
    }
    pub fn mask(&self) -> u8 {
        self.target.write_mask
    }
    pub fn row_bytes(&self) -> usize {
        self.target.width as usize * 4
    }
    pub fn target_size(&self) -> usize {
        self.row_bytes() * self.target.height as usize
    }
}

struct Entry {
    v: Box<[u8]>,
    f: Box<[u8]>,
    program: Program,
}

#[derive(Default)]
pub struct Cache {
    programs: Programs,
    image: ImageCache,
}
#[derive(Default)]
struct Programs(VecDeque<Entry>);
impl Programs {
    fn link(&mut self, v: &[u8], f: &[u8]) -> Result<&Program> {
        if v.len() > MAX_PROGRAM_BYTES || f.len() > MAX_PROGRAM_BYTES {
            return Err("The shader is too large.");
        }
        // Compare every byte up to the terminal exit. A guest can reuse the
        // same address for new code, so an address-only hit is insufficient.
        if let Some(i) = self
            .0
            .iter()
            .position(|e| v.starts_with(&e.v) && f.starts_with(&e.f))
        {
            let hit = self.0.remove(i).ok_or("Missing cached program.")?;
            self.0.push_front(hit);
        } else {
            let program = Program::link(v, f)
                .map_err(|_| "The game uses a shader this preview cannot translate yet.")?;
            let [a, b] = program.lengths();
            let entry = Entry {
                v: v.get(..a).ok_or("Incomplete vertex program.")?.into(),
                f: f.get(..b).ok_or("Incomplete pixel program.")?.into(),
                program,
            };
            if self.0.len() == PROGRAM_LIMIT {
                self.0.pop_back();
            }
            self.0.push_front(entry);
        }
        self.0
            .front()
            .map(|e| &e.program)
            .ok_or("The program cache is empty.")
    }
}
impl Cache {
    pub fn execute(
        &mut self,
        job: Job<'_>,
        memory: &mut dyn GuestMemory,
        backend: &mut dyn Backend,
    ) -> Result<()> {
        let Job {
            draw,
            target,
            vertex,
            fragment,
            bindings,
        } = job;
        let width = target.width as usize;
        let height = target.height as usize;
        let [x, y, w, h] = target.scissor;
        if !(1..=8192).contains(&width)
            || !(1..=8192).contains(&height)
            || w == 0
            || h == 0
            || x.checked_add(w).is_none_or(|r| r > target.width)
            || y.checked_add(h).is_none_or(|b| b > target.height)
            || !(1..=15).contains(&target.write_mask)
        {
            return Err("Invalid drawing area.");
        }
        let layout = match target.gob_y {
            None => None,
            Some(n) if n <= 32 && n.is_power_of_two() => Some(
                ryubing_texture::scanout_layout(target.width, target.height, n)
                    .map_err(|_| "Unsupported texture layout.")?,
            ),
            Some(_) => return Err("Invalid texture height."),
        };
        let size = layout
            .as_ref()
            .map_or(width * height * 4, |l| l.guest_size());
        if size > MAX_TARGET
            || target
                .base
                .checked_add(size as u64)
                .is_none_or(|end| end > (1u64 << 40))
        {
            return Err("The graphics buffer is out of range.");
        }
        for access in [Access::Read, Access::Write] {
            memory
                .check(target.base, size, access)
                .map_err(|_| "Cannot use this graphics buffer.")?;
        }
        let program = self.programs.link(vertex, fragment)?;
        let vertices = draw
            .read_vertices(
                program.needs_position(),
                program.needs_color(),
                |addr, data| {
                    memory.check(addr, data.len(), Access::Read).is_ok()
                        && memory.read(addr, data).is_ok()
                },
            )
            .map_err(|_| "The vertex data could not be read.")?;
        if vertices.is_empty() && draw.index_buffer().is_some() {
            // A strip containing only restarts or incomplete runs is a no-op.
            return Ok(());
        }
        if vertices.len() > MAX_OUTPUT_VERTICES as usize || !vertices.len().is_multiple_of(3) {
            return Err("Incomplete triangle data.");
        }
        let image = program
            .texture_word()
            .map(|word| {
                bindings
                    .image_cached(
                        word,
                        target.base..target.base + size as u64,
                        memory,
                        Some(&mut self.image),
                    )
                    .map_err(|_| "The shader texture or its sampling settings are unavailable.")
            })
            .transpose()?;
        // Stage indices are independent. A single word may be used many
        // times in a shader, but only needs one checked read per draw.
        let mut words = |stage| -> Result<Vec<u32>> {
            program
                .constants(stage)
                .iter()
                .map(|key| {
                    bindings
                        .constant(stage, u32::from(key.slot), u32::from(key.word), memory)
                        .map_err(|_| "The shader requested unavailable constant data.")
                })
                .collect()
        };
        let pass = Pass {
            vertex_words: words(Stage::Vertex)?,
            fragment_words: words(Stage::Fragment)?,
            image,
            target,
            program,
            vertices,
        };
        let mut pixels = Vec::new();
        pixels
            .try_reserve_exact(size)
            .map_err(|_| "The picture is too large.")?;
        pixels.resize(size, 0);
        memory
            .read(target.base, &mut pixels)
            .map_err(|_| "The drawing surface could not be read.")?;
        if let Some(layout) = layout {
            let mut linear = layout
                .unswizzle(&pixels)
                .map_err(|_| "Cannot unpack this texture.")?;
            backend.triangles(&pass, &mut linear)?;
            // Preserve the untouched padding in the original guest allocation.
            layout
                .swizzle_into(&linear, &mut pixels)
                .map_err(|_| "Cannot pack this texture.")?;
        } else {
            backend.triangles(&pass, &mut pixels)?;
        }
        memory
            .write_tracked(target.base, &pixels)
            .map_err(|_| "The graphics buffer could not be updated.")
    }
}
pub struct Job<'a> {
    pub draw: &'a Draw,
    pub target: ColorTarget,
    pub vertex: &'a [u8],
    pub fragment: &'a [u8],
    pub bindings: &'a Bindings,
}
