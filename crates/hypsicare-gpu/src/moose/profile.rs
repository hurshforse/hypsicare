//! GPU timestamps and pipeline statistics of the renderer's passes, for the measurement tools
//! (`examples/frame_profile.rs`). Off unless [`super::render::MooseRenderer::enable_profiler`] or
//! `enable_statistics` is called, and the application calls neither.
//!
//! Each profiled frame owns [`FRAME_BYTES`] of a resolve buffer that is read back once, after the last frame.

use crate::device::GpuHandle;
use crate::error::GpuError;
use crate::util::{read_buffer, with_error_scope};

/// One pass of a frame, in submission order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProfiledPass {
    /// Feather simulation step (compute; the rest pose pass after a reset is not timed).
    Sim,
    /// Key light shadow layer.
    Shadow0,
    /// First rim light shadow layer.
    Shadow1,
    /// Second rim light shadow layer.
    Shadow2,
    /// Planar reflection.
    Reflection,
    /// Main HDR pass.
    Main,
    /// Tonemap into the output texture.
    Tonemap,
}

impl ProfiledPass {
    /// All passes, in submission order.
    pub const ALL: [Self; PASSES] =
        [Self::Sim, Self::Shadow0, Self::Shadow1, Self::Shadow2, Self::Reflection, Self::Main, Self::Tonemap];
    /// The shadow layers, by layer index.
    pub const SHADOWS: [Self; 3] = [Self::Shadow0, Self::Shadow1, Self::Shadow2];

    /// Short name for tables.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Sim => "sim",
            Self::Shadow0 => "shadow0",
            Self::Shadow1 => "shadow1",
            Self::Shadow2 => "shadow2",
            Self::Reflection => "reflection",
            Self::Main => "main",
            Self::Tonemap => "tonemap",
        }
    }
}

/// Number of passes.
pub const PASSES: usize = 7;
/// Names of the three parts of the main pass that the marks split off.
pub const MAIN_PARTS: [&str; 3] = ["main.meshes", "main.strands", "main.floor"];
/// Timestamps of one frame: begin and end of every pass, then the three marks inside the main pass.
const SLOTS: u32 = (PASSES as u32) * 2 + 3;
/// Resolve buffer bytes per frame (also the required alignment of a resolve destination).
const FRAME_BYTES: u64 = wgpu::QUERY_RESOLVE_BUFFER_ALIGNMENT;
const MARK_BASE: u32 = (PASSES as u32) * 2;
/// Set in a frame's mask when the marks inside the main pass were written.
const MARKS_BIT: u32 = 1 << PASSES;

/// GPU times of one frame, in nanoseconds.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct FrameProfile {
    /// Duration of each pass in [`ProfiledPass::ALL`] order; `None` when it did not run.
    pub pass_ns: [Option<f64>; PASSES],
    /// Meshes (with the backdrop), strands and floor parts of the main pass ([`MAIN_PARTS`]); `None` without
    /// `TIMESTAMP_QUERY_INSIDE_PASSES`. Approximate: GPUs overlap the draws of one pass.
    pub main_parts_ns: [Option<f64>; 3],
    /// First begin of the frame on the GPU clock.
    pub begin_ns: f64,
    /// Last end of the frame on the GPU clock.
    pub end_ns: f64,
    /// Last end minus first begin, subtracted in ticks: the two absolute times above are too large to keep
    /// every nanosecond in an `f64`.
    pub span_ns: f64,
}

impl FrameProfile {
    /// Last end minus first begin. With two frames in flight the first begin may be taken while the previous
    /// frame is still running, so this can include time shared with it.
    #[must_use]
    pub fn whole_ns(&self) -> f64 {
        self.span_ns
    }
}

/// Timestamp recorder of up to `max` frames.
#[derive(Debug)]
pub(super) struct Profiler {
    set: wgpu::QuerySet,
    resolve: wgpu::Buffer,
    /// Which passes each recorded frame ran.
    frames: Vec<u32>,
    max: u32,
    inside: bool,
    period: f64,
}

impl Profiler {
    pub(super) fn new(device: &wgpu::Device, queue: &wgpu::Queue, max: u32) -> Option<Self> {
        let features = device.features();
        if max == 0 || !features.contains(wgpu::Features::TIMESTAMP_QUERY) {
            return None;
        }
        let ((set, resolve), err) = with_error_scope(device, || {
            let set = device.create_query_set(&wgpu::QuerySetDescriptor {
                label: Some("moose timestamps"),
                ty: wgpu::QueryType::Timestamp,
                count: SLOTS,
            });
            (set, resolve_buffer(device, u64::from(max) * FRAME_BYTES))
        });
        if err.is_some() {
            return None;
        }
        Some(Self {
            set,
            resolve,
            frames: Vec::new(),
            max,
            inside: features.contains(wgpu::Features::TIMESTAMP_QUERY_INSIDE_PASSES),
            period: f64::from(queue.get_timestamp_period()),
        })
    }

    pub(super) fn recording(&self) -> bool {
        (self.frames.len() as u32) < self.max
    }

    pub(super) fn compute_writes(&self, pass: ProfiledPass) -> Option<wgpu::ComputePassTimestampWrites<'_>> {
        let first = pass as u32 * 2;
        Some(wgpu::ComputePassTimestampWrites {
            query_set: &self.set,
            beginning_of_pass_write_index: Some(first),
            end_of_pass_write_index: Some(first + 1),
        })
    }

    pub(super) fn render_writes(&self, pass: ProfiledPass) -> Option<wgpu::RenderPassTimestampWrites<'_>> {
        let first = pass as u32 * 2;
        Some(wgpu::RenderPassTimestampWrites {
            query_set: &self.set,
            beginning_of_pass_write_index: Some(first),
            end_of_pass_write_index: Some(first + 1),
        })
    }

    /// Writes mark `index` (0 to 2) inside the main pass, when the device can.
    pub(super) fn mark(&self, pass: &mut wgpu::RenderPass<'_>, index: u32) {
        if self.inside {
            pass.write_timestamp(&self.set, MARK_BASE + index);
        }
    }

    /// Resolves this frame's queries. Slots of passes that did not run hold no meaning and are skipped on
    /// reading, by the mask stored here.
    pub(super) fn finish_frame(&mut self, enc: &mut wgpu::CommandEncoder, ran: &[ProfiledPass]) {
        if !self.recording() {
            return;
        }
        let mut mask = ran.iter().fold(0, |m, p| m | 1 << *p as u32);
        if self.inside {
            mask |= MARKS_BIT;
        }
        let offset = self.frames.len() as u64 * FRAME_BYTES;
        enc.resolve_query_set(&self.set, 0..SLOTS, &self.resolve, offset);
        self.frames.push(mask);
    }

    pub(super) fn read(&self, gpu: &GpuHandle) -> Result<Vec<FrameProfile>, GpuError> {
        if self.frames.is_empty() {
            return Ok(Vec::new());
        }
        let size = self.frames.len() as u64 * FRAME_BYTES;
        let raw = read_buffer(&gpu.device, &gpu.queue, &self.resolve, 0, size, None, Some(&gpu.faults))?;
        Ok(self
            .frames
            .iter()
            .zip(raw.as_chunks::<{ FRAME_BYTES as usize }>().0)
            .map(|(&mask, bytes)| decode(mask, &words(bytes), self.period))
            .collect())
    }
}

/// Turns one frame's raw ticks into durations.
fn decode(mask: u32, ticks: &[u64], period: f64) -> FrameProfile {
    let tick = |slot: u32| ticks[slot as usize];
    // Subtracted as integers first; a counter that runs backwards reads as zero.
    let between = |from: u64, to: u64| to.saturating_sub(from) as f64 * period;
    let mut out = FrameProfile::default();
    let (mut first, mut last) = (u64::MAX, 0);
    for pass in ProfiledPass::ALL {
        if mask & (1 << pass as u32) == 0 {
            continue;
        }
        let (begin, end) = (tick(pass as u32 * 2), tick(pass as u32 * 2 + 1));
        out.pass_ns[pass as usize] = Some(between(begin, end));
        first = first.min(begin);
        last = last.max(end);
    }
    out.begin_ns = if first == u64::MAX { f64::INFINITY } else { first as f64 * period };
    out.end_ns = last as f64 * period;
    out.span_ns = between(first, last);
    if mask & MARKS_BIT != 0 && mask & (1 << ProfiledPass::Main as u32) != 0 {
        let mut from = tick(ProfiledPass::Main as u32 * 2);
        for (i, part) in out.main_parts_ns.iter_mut().enumerate() {
            let to = tick(MARK_BASE + i as u32);
            *part = Some(between(from, to));
            from = to;
        }
    }
    out
}

/// Pipeline statistics of one render pass.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PassStatistics {
    /// Vertex shader invocations.
    pub vertex_invocations: u64,
    /// Primitives that reached the clipper (triangles submitted).
    pub clipper_invocations: u64,
    /// Primitives the clipper passed on to rasterisation.
    pub clipper_primitives: u64,
    /// Fragment shader invocations.
    pub fragment_invocations: u64,
}

/// Values per query, in the bit order of [`statistics_types`].
const STATS: u64 = 4;

fn statistics_types() -> wgpu::PipelineStatisticsTypes {
    wgpu::PipelineStatisticsTypes::VERTEX_SHADER_INVOCATIONS
        | wgpu::PipelineStatisticsTypes::CLIPPER_INVOCATIONS
        | wgpu::PipelineStatisticsTypes::CLIPPER_PRIMITIVES_OUT
        | wgpu::PipelineStatisticsTypes::FRAGMENT_SHADER_INVOCATIONS
}

/// Counts the work of one frame's render passes.
#[derive(Debug)]
pub(super) struct StatisticsRecorder {
    set: wgpu::QuerySet,
    resolve: wgpu::Buffer,
    /// The passes of the counted frame; `None` until it was rendered.
    ran: Option<Vec<ProfiledPass>>,
}

impl StatisticsRecorder {
    pub(super) fn new(device: &wgpu::Device) -> Option<Self> {
        if !device.features().contains(wgpu::Features::PIPELINE_STATISTICS_QUERY) {
            return None;
        }
        let ((set, resolve), err) = with_error_scope(device, || {
            let set = device.create_query_set(&wgpu::QuerySetDescriptor {
                label: Some("moose statistics"),
                ty: wgpu::QueryType::PipelineStatistics(statistics_types()),
                count: PASSES as u32,
            });
            (set, resolve_buffer(device, PASSES as u64 * STATS * 8))
        });
        if err.is_some() {
            return None;
        }
        Some(Self { set, resolve, ran: None })
    }

    pub(super) fn pending(&self) -> bool {
        self.ran.is_none()
    }

    /// Starts the query of `pass`; the caller ends it before the pass ends.
    pub(super) fn begin(&self, encoder: &mut wgpu::RenderPass<'_>, pass: ProfiledPass) {
        encoder.begin_pipeline_statistics_query(&self.set, pass as u32);
    }

    pub(super) fn finish_frame(&mut self, enc: &mut wgpu::CommandEncoder, ran: &[ProfiledPass]) {
        if self.pending() {
            enc.resolve_query_set(&self.set, 0..PASSES as u32, &self.resolve, 0);
            self.ran = Some(ran.to_vec());
        }
    }

    pub(super) fn read(&self, gpu: &GpuHandle) -> Result<Vec<(ProfiledPass, PassStatistics)>, GpuError> {
        let Some(ran) = &self.ran else { return Ok(Vec::new()) };
        let size = PASSES as u64 * STATS * 8;
        let raw = read_buffer(&gpu.device, &gpu.queue, &self.resolve, 0, size, None, Some(&gpu.faults))?;
        let values = words(&raw);
        Ok(ProfiledPass::ALL
            .into_iter()
            .filter(|p| ran.contains(p))
            .map(|p| {
                let v = &values[p as usize * STATS as usize..];
                let stats = PassStatistics {
                    vertex_invocations: v[0],
                    clipper_invocations: v[1],
                    clipper_primitives: v[2],
                    fragment_invocations: v[3],
                };
                (p, stats)
            })
            .collect())
    }
}

fn resolve_buffer(device: &wgpu::Device, size: u64) -> wgpu::Buffer {
    device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("moose query resolve"),
        size,
        usage: wgpu::BufferUsages::QUERY_RESOLVE | wgpu::BufferUsages::COPY_SRC,
        mapped_at_creation: false,
    })
}

fn words(bytes: &[u8]) -> Vec<u64> {
    bytes.as_chunks::<8>().0.iter().map(|b| u64::from_le_bytes(*b)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn passes_that_did_not_run_are_left_out_of_a_frame() {
        let mut ticks = [0u64; SLOTS as usize];
        let main = ProfiledPass::Main as usize * 2;
        (ticks[main], ticks[main + 1]) = (100, 160);
        ticks[MARK_BASE as usize..].copy_from_slice(&[110, 130, 155]);
        // A slot of a pass that did not run holds garbage and must not count.
        ticks[0] = 1;
        let f = decode(1 << ProfiledPass::Main as u32 | MARKS_BIT, &ticks, 2.0);
        assert_eq!(f.pass_ns[ProfiledPass::Main as usize], Some(120.0));
        assert_eq!(f.pass_ns[ProfiledPass::Sim as usize], None);
        assert_eq!(f.main_parts_ns, [Some(20.0), Some(40.0), Some(50.0)]);
        assert_eq!(f.whole_ns(), 120.0);
    }

    #[test]
    fn durations_keep_every_tick_of_a_large_clock() {
        let mut ticks = [0u64; SLOTS as usize];
        let main = ProfiledPass::Main as usize * 2;
        // Far above 2^53, where neighbouring `f64` values are hundreds of ticks apart.
        (ticks[main], ticks[main + 1]) = (1 << 61, (1 << 61) + 7);
        let f = decode(1 << ProfiledPass::Main as u32, &ticks, 1.0);
        assert_eq!(f.pass_ns[ProfiledPass::Main as usize], Some(7.0));
        assert_eq!(f.whole_ns(), 7.0);
    }
}
