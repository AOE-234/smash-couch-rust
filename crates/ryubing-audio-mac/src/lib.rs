//! Mac audio output. The emulator sends 5 ms blocks to a bounded queue.
//! The AudioToolbox callback only consumes ready PCM, independently of
//! Metal presentation. No allocation, guest memory or locks in the callback.
#![cfg(target_os = "macos")]
use crossbeam_queue::ArrayQueue;
use objc2_audio_toolbox::{
    AudioQueueAllocateBuffer, AudioQueueBufferRef, AudioQueueDispose, AudioQueueEnqueueBuffer,
    AudioQueueNewOutput, AudioQueueRef, AudioQueueStart,
};
use objc2_core_audio_types::{
    AudioStreamBasicDescription, kAudioFormatFlagIsPacked, kAudioFormatFlagIsSignedInteger,
    kAudioFormatLinearPCM,
};
use ryubing_audio_out::{TARGET_SAMPLE_COUNT, TARGET_SAMPLE_RATE};
use std::{
    ffi::c_void,
    io,
    ptr::{self, NonNull},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicI32, Ordering},
    },
};

const SLOTS: usize = 3;
const CAPACITY: usize = 5;
pub const SAMPLES: usize = TARGET_SAMPLE_COUNT * 2;
type Samples = [i16; SAMPLES];
const SIZE: u32 = size_of::<Samples>() as u32;

struct RenderQueue {
    pcm: ArrayQueue<Samples>,
    stopped: AtomicBool,
    failure: AtomicI32,
}
impl RenderQueue {
    fn new() -> Self {
        Self {
            pcm: ArrayQueue::new(CAPACITY),
            stopped: AtomicBool::new(false),
            failure: AtomicI32::new(0),
        }
    }
    fn take(&self) -> Samples {
        self.pcm.pop().unwrap_or([0; SAMPLES])
    }
}

pub struct Output {
    queue: AudioQueueRef,
    buffers: [AudioQueueBufferRef; SLOTS],
    state: Arc<RenderQueue>,
    running: bool,
}
fn status(n: i32) -> io::Result<()> {
    if n == 0 {
        Ok(())
    } else {
        Err(io::Error::other(format!(
            "Mac audio output could not continue (status {n})."
        )))
    }
}

/// The queue owns each buffer until it is delivered to this callback.
/// Newly allocated buffers are filled the same way before AudioQueueStart.
unsafe fn send(queue: AudioQueueRef, buffer: AudioQueueBufferRef, samples: &Samples) -> i32 {
    // SAFETY: These buffers are allocated exactly once, have a verified
    // capacity, and are exclusively accessible until the enqueue call.
    unsafe {
        ptr::copy_nonoverlapping(
            samples.as_ptr().cast::<u8>(),
            (*buffer).mAudioData.as_ptr().cast(),
            SIZE as usize,
        );
        (*buffer).mAudioDataByteSize = SIZE;
        AudioQueueEnqueueBuffer(queue, buffer, 0, ptr::null())
    }
}
unsafe extern "C-unwind" fn completed(
    data: *mut c_void,
    queue: AudioQueueRef,
    buffer: AudioQueueBufferRef,
) {
    if data.is_null() || queue.is_null() || buffer.is_null() {
        return;
    }
    // SAFETY: Arc storage remains stable until synchronous disposal completes.
    // Drop keeps the storage alive even in the event of a disposal error.
    let state = unsafe { &*data.cast::<RenderQueue>() };
    if state.stopped.load(Ordering::Acquire) {
        return;
    }
    // SAFETY: Only fully initialized buffers from this output are submitted.
    let n = unsafe { send(queue, buffer, &state.take()) };
    if n != 0 {
        state.failure.store(n, Ordering::Release)
    }
}

impl Output {
    pub fn open() -> io::Result<Self> {
        let mut format = AudioStreamBasicDescription {
            mSampleRate: TARGET_SAMPLE_RATE as f64,
            mFormatID: kAudioFormatLinearPCM,
            mFormatFlags: kAudioFormatFlagIsSignedInteger | kAudioFormatFlagIsPacked,
            mBytesPerPacket: 4,
            mFramesPerPacket: 1,
            mBytesPerFrame: 4,
            mChannelsPerFrame: 2,
            mBitsPerChannel: 16,
            mReserved: 0,
        };
        let mut queue = ptr::null_mut();
        let state = Arc::new(RenderQueue::new());
        // SAFETY: The format and output slot are valid for this call. The
        // callback never owns the context pointer or constructs an Arc from it.
        status(unsafe {
            AudioQueueNewOutput(
                NonNull::from(&mut format),
                Some(completed),
                Arc::as_ptr(&state).cast_mut().cast(),
                None,
                None,
                0,
                NonNull::from(&mut queue),
            )
        })?;
        if queue.is_null() {
            return Err(io::Error::other("Your Mac has no current sound output."));
        }
        let mut output = Self {
            queue,
            buffers: [ptr::null_mut(); SLOTS],
            state,
            running: false,
        };
        for slot in output.buffers.iter_mut() {
            // SAFETY: Each successful allocation belongs to queue. No buffer
            // has been submitted and the queue is not running yet.
            unsafe {
                status(AudioQueueAllocateBuffer(
                    queue,
                    SIZE,
                    NonNull::from(&mut *slot),
                ))?;
                let b = (*slot)
                    .as_ref()
                    .ok_or_else(|| io::Error::other("No audio buffer is available."))?;
                if b.mAudioDataBytesCapacity < SIZE {
                    return Err(io::Error::other("The Mac audio buffer is too small."));
                }
            }
        }
        Ok(output)
    }
    /// Never consume more guest samples than we can enqueue. Only the audio
    /// callback removes blocks. The caller is the sole producer.
    pub fn fill<E: From<io::Error>>(
        &mut self,
        mut source: impl FnMut(&mut [i16]) -> Result<(), E>,
    ) -> Result<(), E> {
        status(self.state.failure.load(Ordering::Acquire))?;
        if !self.running {
            for &buffer in &self.buffers {
                let mut pcm = [0i16; SAMPLES];
                source(&mut pcm)?;
                // SAFETY: These slots are ours until their first enqueue.
                status(unsafe { send(self.queue, buffer, &pcm) })?;
            }
            // SAFETY: A fully primed live queue. No start time is specified.
            status(unsafe { AudioQueueStart(self.queue, ptr::null()) })?;
            self.running = true;
        }
        for _ in 0..CAPACITY {
            if self.state.pcm.is_full() {
                break;
            }
            let mut pcm = [0i16; SAMPLES];
            source(&mut pcm)?;
            self.state
                .pcm
                .push(pcm)
                .map_err(|_| io::Error::other("Audio buffer ownership changed."))?;
        }
        Ok(())
    }
}
impl Drop for Output {
    fn drop(&mut self) {
        self.state.stopped.store(true, Ordering::Release);
        // SAFETY: Disposal outside the callback is synchronous. A failed
        // disposal must never leave a dangling callback context.
        if unsafe { AudioQueueDispose(self.queue, true) } != 0 {
            std::mem::forget(Arc::clone(&self.state));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn output_has_a_finite_capacity_and_uses_silence_on_underrun() {
        let state = RenderQueue::new();
        for n in 0..CAPACITY {
            state.pcm.push([n as i16 + 5; SAMPLES]).unwrap()
        }
        assert!(state.pcm.push([0; SAMPLES]).is_err());
        for n in 0..CAPACITY {
            assert_eq!(state.take(), [n as i16 + 5; SAMPLES]);
        }
        assert_eq!(state.take(), [0; SAMPLES]);
    }
}
