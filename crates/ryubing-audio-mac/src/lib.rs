//! Output only. AudioToolbox owns three fixed-size buffers. All emulation
//! and buffer filling stays on the player thread. Apple's completion callback
//! only marks a slot reusable, without allocating, waiting or touching a guest.
#![cfg(target_os = "macos")]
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
    sync::atomic::{AtomicBool, Ordering},
};

const SLOTS: usize = 3;
pub const SAMPLES: usize = TARGET_SAMPLE_COUNT * 2;
const SIZE: u32 = (SAMPLES * size_of::<i16>()) as u32;
type Flags = [AtomicBool; SLOTS];

pub struct Output {
    queue: AudioQueueRef,
    buffers: [AudioQueueBufferRef; SLOTS],
    ready: Option<Box<Flags>>,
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

unsafe extern "C-unwind" fn completed(
    _: *mut c_void,
    _: AudioQueueRef,
    buffer: AudioQueueBufferRef,
) {
    if buffer.is_null() {
        return;
    }
    // SAFETY: The queue only enqueues buffers with a pointer to their stable
    // boxed flag. Drop synchronously closes the queue before releasing them.
    // The pointer is read before publishing the slot, with no later buffer use.
    let flag = unsafe { (*buffer).mUserData.cast::<AtomicBool>() };
    if let Some(flag) = unsafe { flag.as_ref() } {
        flag.store(true, Ordering::Release)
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
        // SAFETY: The format and queue storage are live for the call. No
        // user-data reference is retained by the system outside the buffers.
        status(unsafe {
            AudioQueueNewOutput(
                NonNull::from(&mut format),
                Some(completed),
                ptr::null_mut(),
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
            ready: Some(Box::new(std::array::from_fn(|_| AtomicBool::new(true)))),
            running: false,
        };
        let flags = output
            .ready
            .as_ref()
            .ok_or_else(|| io::Error::other("Audio setup was interrupted."))?;
        for (slot, flag) in output.buffers.iter_mut().zip(flags.iter()) {
            // SAFETY: Each successful allocation belongs to queue. No buffer
            // has been submitted, so this thread has exclusive write access.
            unsafe {
                status(AudioQueueAllocateBuffer(
                    queue,
                    SIZE,
                    NonNull::from(&mut *slot),
                ))?;
                let b = (*slot)
                    .as_mut()
                    .ok_or_else(|| io::Error::other("No audio buffer is available."))?;
                if b.mAudioDataBytesCapacity < SIZE {
                    return Err(io::Error::other("The Mac audio buffer is too small."));
                }
                b.mUserData = ptr::from_ref(flag).cast_mut().cast();
            }
        }
        Ok(output)
    }
    /// A bounded batch avoids a feedback loop if callbacks are very fast.
    pub fn fill<E: From<io::Error>>(
        &mut self,
        mut source: impl FnMut(&mut [i16]) -> Result<(), E>,
    ) -> Result<(), E> {
        let Some(flags) = self.ready.as_ref() else {
            return Ok(());
        };
        for (flag, &buffer) in flags.iter().zip(&self.buffers) {
            if !flag.swap(false, Ordering::AcqRel) {
                continue;
            }
            let mut samples = [0i16; SAMPLES];
            if let Err(e) = source(&mut samples) {
                flag.store(true, Ordering::Release);
                return Err(e);
            }
            // SAFETY: The slot is ours until enqueue succeeds. The checked
            // capacity covers the exact byte count. No buffer reference is
            // retained across handoff to AudioToolbox.
            let result = unsafe {
                ptr::copy_nonoverlapping(
                    samples.as_ptr().cast::<u8>(),
                    (*buffer).mAudioData.as_ptr().cast(),
                    SIZE as usize,
                );
                (*buffer).mAudioDataByteSize = SIZE;
                AudioQueueEnqueueBuffer(self.queue, buffer, 0, ptr::null())
            };
            if result != 0 {
                flag.store(true, Ordering::Release);
                return Err(status(result).unwrap_err().into());
            }
        }
        if !self.running {
            // SAFETY: Only initialized, submitted buffers belong to the queue.
            status(unsafe { AudioQueueStart(self.queue, ptr::null()) })?;
            self.running = true;
        }
        Ok(())
    }
}
impl Drop for Output {
    fn drop(&mut self) {
        // SAFETY: Dispose is synchronous and called outside the callback.
        // On system failure retain the tiny flag allocation for any callbacks
        // still in flight. Never free a slot while a callback could use it.
        if unsafe { AudioQueueDispose(self.queue, true) } != 0
            && let Some(flags) = self.ready.take()
        {
            let _ = Box::leak(flags);
        }
    }
}
