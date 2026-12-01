//! AVSpeech render of a long, many-sentence line (macOS): `writeUtterance:toBufferCallback:`
//! renders such text in pieces and sends a zero-length buffer after each, so the render must not
//! stop at the first. Prints the rendered length for a growing number of sentences; the seconds
//! should grow with the text. Then full renders straight after cut ones: the frame counts should
//! all match.
//!     cargo run -p loadstar-speech --example avspeech_long_render

#[cfg(target_os = "macos")]
fn main() {
    use loadstar_speech::Params;
    use loadstar_speech::backend::StreamSink;
    use loadstar_speech::backend::{Backend, RenderBackend};
    use loadstar_speech::backends::avspeech::{AvSpeechBackend, AvSpeechRender};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{Duration, Instant};

    /// Counts what it is given; gone once it has `limit` frames.
    struct Count {
        frames: AtomicUsize,
        limit: usize,
    }
    impl StreamSink for Count {
        fn write(&self, samples: &[f32], channels: u32, _rate: u32) -> bool {
            self.frames
                .fetch_add(samples.len() / channels.max(1) as usize, Ordering::Relaxed);
            !self.abandoned()
        }
        fn finish(&self) {}
        fn abandoned(&self) -> bool {
            self.frames.load(Ordering::Relaxed) >= self.limit
        }
    }

    let worker = std::thread::spawn(|| {
        let Some(leaf) = AvSpeechBackend::new().probe().into_iter().next() else {
            println!("no AVSpeech voices");
            return;
        };
        let mut render = AvSpeechRender::new();
        let sentence =
            "This is sentence number {n} of a long line, and it should be heard in full. ";
        for count in [1usize, 4, 12, 44] {
            let text: String = (1..=count)
                .map(|n| sentence.replace("{n}", &n.to_string()))
                .collect();
            let t = Instant::now();
            match render.render(leaf.selector, &text, &Params::default(), false) {
                Ok(pcm) => println!(
                    "{count:>2} sentences, {:>4} chars: {:>6.2} s of audio (rendered in {:.2?})",
                    text.len(),
                    pcm.frames() as f64 / pcm.rate.max(1) as f64,
                    t.elapsed()
                ),
                Err(e) => println!("{count} sentences: {e:?}"),
            }
        }

        // A cut render must not end the next one early: its cancellation can arrive late.
        let line: String = (1..=6)
            .map(|n| sentence.replace("{n}", &n.to_string()))
            .collect();
        for round in 1..=5 {
            let cut = Arc::new(Count {
                frames: AtomicUsize::new(0),
                limit: 20_000,
            });
            let _ = render.render_streaming(leaf.selector, &line, &Params::default(), false, cut);
            let full = Arc::new(Count {
                frames: AtomicUsize::new(0),
                limit: usize::MAX,
            });
            let r = render.render_streaming(
                leaf.selector,
                &line,
                &Params::default(),
                false,
                Arc::clone(&full) as Arc<dyn StreamSink>,
            );
            println!(
                "after a cut, round {round}: {} frames ({r:?})",
                full.frames.load(Ordering::Relaxed)
            );
        }
    });
    // Render buffers arrive on the main queue: service it, as a game's event loop would.
    while !worker.is_finished() {
        run_main_loop(Duration::from_millis(5));
    }
    worker.join().unwrap();
}

#[cfg(target_os = "macos")]
fn run_main_loop(d: std::time::Duration) {
    use std::ffi::c_void;
    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        static kCFRunLoopDefaultMode: *const c_void;
        fn CFRunLoopRunInMode(mode: *const c_void, seconds: f64, return_after_source: u8) -> i32;
    }
    // SAFETY: CoreFoundation's own mode constant; runs the main thread's loop.
    unsafe {
        CFRunLoopRunInMode(kCFRunLoopDefaultMode, d.as_secs_f64(), 0);
    }
}

#[cfg(not(target_os = "macos"))]
fn main() {
    eprintln!("macOS only");
}
