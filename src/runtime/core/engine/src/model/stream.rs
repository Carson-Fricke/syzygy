//! Read provider frames off-thread and commit buffered deltas while the turn remains responsive.
use super::*;

impl Turn<'_> {
    pub(crate) fn stream(
        &mut self,
        invocation: &mut Invocation,
        provider: Arc<dyn Transport>,
        history: Vec<ModelItem>,
        mut options: RequestOptions,
    ) -> Result<Streamed, Error> {
        let lifetime = Arc::new(());
        options.cancellation = Some(Cancellation::new(&lifetime));
        let binding = invocation.binding.clone();
        let row = options
            .provider_model
            .clone()
            .ok_or_else(|| Error::Invalid("missing admitted provider model".into()))?;
        let (poll, flush) = (self.engine.settings().poll, self.engine.settings().flush);
        // Open the stream on the reader thread too. Waiting for the HTTP
        // headers can take just as long as waiting for the next frame.
        let open = std::iter::once_with(move || -> FrameStream {
            let request = Prepared {
                history: &history,
                options: &options,
                binding: &binding,
            };
            match dispatch(provider.as_ref(), &request, &row) {
                Ok(frames) => frames,
                Err(error) => Box::new(std::iter::once(Err(error))),
            }
        });
        let mut frames = Producer::start(Box::new(open.flatten()));
        let tick = flush.min(poll).max(Duration::from_millis(5));
        let mut polled = Instant::now();
        let host = self.engine.host();
        loop {
            let frame = frames.next(tick);
            let check = polled.elapsed() >= poll;
            if check {
                self.alive()?;
            }
            match frame {
                Some(Ok(Frame::Delta(_))) if invocation.filter.is_some() => {}
                Some(Ok(Frame::Delta(delta))) => {
                    if invocation.own {
                        invocation.streamed |= delta.channel == OutputChannel::Text;
                        host.output(&self.conversation, &invocation.id, &delta);
                    }
                    invocation.record(delta);
                }
                Some(Ok(Frame::Completed(reply))) => {
                    if invocation.own
                        && invocation.filter.is_none()
                        && !invocation.streamed
                        && !reply.text.is_empty()
                    {
                        let whole = OutputDelta {
                            channel: OutputChannel::Text,
                            text: reply.text.clone(),
                        };
                        host.output(&self.conversation, &invocation.id, &whole);
                    }
                    return Ok(Streamed::Completed(reply));
                }
                Some(Err(mut error)) => {
                    // Failed responses may contain the entire unapproved answer.
                    if invocation.filter.is_some() && !error.evidence.is_null() {
                        *error.evidence = Value::Null;
                        error.message = "Provider response failed before output filtering".into();
                    }
                    return Ok(Streamed::Failed(error));
                }
                None if frames.ended() => {
                    return Ok(Streamed::Failed(ProviderError::transient(
                        "the provider stream ended before its reply completed",
                    )));
                }
                None => {}
            }
            if invocation.due(flush) {
                self.flush(invocation)?;
            }
            if check {
                polled = Instant::now();
                self.observe()?;
                if let Some(interrupt) = self.seen.interrupt() {
                    return Ok(Streamed::Interrupted(interrupt));
                }
            }
        }
    }

    /// Make the output that waits durable, one `output` entry per batch.
    fn flush(&mut self, invocation: &mut Invocation) -> Result<(), Error> {
        let mut entries = vec![];
        while let Some(batch) = invocation.buffer.next_batch() {
            invocation.fragments += 1;
            let entry = entries::output(
                &invocation.id,
                invocation.fragments,
                batch.channel,
                batch.offset,
                &batch.text,
            );
            entries.push(entry);
            if !invocation.buffer.commit_batch(&batch) {
                return Err(Error::Invalid(
                    "streamed output changed while it was stored".into(),
                ));
            }
        }
        if !entries.is_empty() {
            self.write(&entries, &[])?;
        }
        invocation.buffer.finish_flush();
        invocation.flushed = Instant::now();
        Ok(())
    }
}

/// What the frame-reading thread hands the turn.
enum Produced {
    Frame(Result<Frame, ProviderError>),
    /// The provider's stream panicked; the turn panics with it.
    Panic(Box<dyn std::any::Any + Send>),
    End,
}

/// A provider stream read on a thread of its own, one frame for each ask,
/// so the engine thread can make waiting output durable while the provider
/// is idle. When the engine stops asking, a reader that waits for an ask
/// drops the stream at once, which closes the provider's connection before
/// the turn goes on; one still reading drops it when its frame arrives.
struct Producer {
    asks: Option<mpsc::Sender<()>>,
    frames: mpsc::Receiver<Produced>,
    reader: Option<thread::JoinHandle<()>>,
    asked: bool,
    ended: bool,
}

impl Producer {
    fn start(mut frames: FrameStream) -> Self {
        let (asks, asked) = mpsc::channel::<()>();
        let (sender, receiver) = mpsc::channel();
        let reader = thread::spawn(move || {
            while asked.recv().is_ok() {
                let next = panic::catch_unwind(AssertUnwindSafe(|| frames.next()));
                let produced = match next {
                    Ok(Some(frame)) => Produced::Frame(frame),
                    Ok(None) => Produced::End,
                    Err(payload) => Produced::Panic(payload),
                };
                let last = !matches!(produced, Produced::Frame(_));
                if sender.send(produced).is_err() || last {
                    break;
                }
            }
            drop(frames);
        });
        Self {
            asks: Some(asks),
            frames: receiver,
            reader: Some(reader),
            asked: false,
            ended: false,
        }
    }

    /// The next frame, or None when none arrived within `wait` or the
    /// stream ended.
    fn next(&mut self, wait: Duration) -> Option<Result<Frame, ProviderError>> {
        if self.ended {
            return None;
        }
        if !self.asked {
            let asked = self.asks.as_ref().is_some_and(|asks| asks.send(()).is_ok());
            if !asked {
                self.ended = true;
                return None;
            }
            self.asked = true;
        }
        match self.frames.recv_timeout(wait) {
            Ok(Produced::Frame(frame)) => {
                self.asked = false;
                Some(frame)
            }
            Ok(Produced::Panic(payload)) => {
                self.ended = true;
                panic::resume_unwind(payload)
            }
            Ok(Produced::End) | Err(mpsc::RecvTimeoutError::Disconnected) => {
                self.ended = true;
                None
            }
            Err(mpsc::RecvTimeoutError::Timeout) => None,
        }
    }

    fn ended(&self) -> bool {
        self.ended
    }
}

impl Drop for Producer {
    fn drop(&mut self) {
        self.asks.take();
        if let Some(reader) = self.reader.take()
            && (!self.asked || self.ended)
        {
            // The reader is between frames or done: it drops the stream now.
            let _ = reader.join();
        }
    }
}
