use super::*;

impl shell::BackgroundJobs for LocalShell {
    fn stop_background(&self, owner: &Owner, job: &str) -> bool {
        lock(&self.stops)
            .get(&job_key(owner, job))
            .is_some_and(|stop| stop.send(()).is_ok())
    }

    /// The command runs as a job of `owner`'s conversation, held here. When
    /// it ends the job records how, and the conversation gets the notice
    /// `task.ended` words.
    fn background(
        &self,
        shell: &shell::Command,
        owner: Owner,
        mut task: Background,
    ) -> Result<(), String> {
        permitted(shell)?;
        let _launching = self.begin()?;
        let held = hold(&owner, &task.job).map_err(text)?;
        let started = Instant::now();
        let deadline = started + shell.limit.duration;
        if let Some(directory) = task
            .output
            .parent()
            .filter(|path| !path.as_os_str().is_empty())
        {
            std::fs::create_dir_all(directory).map_err(text)?;
        }
        let file = File::create(&task.output).map_err(text)?;
        if let Some(source) = task.socket.take() {
            let send = task
                .on_line
                .take()
                .ok_or("websocket needs an event consumer")?;
            let watch = socket::open(source, deadline)?;
            let job = Job::new(&task.job, BACKGROUND)
                .with_detail(json!({"output":task.output,"source":"websocket"}));
            start_job(&owner, job, None).map_err(text)?;
            self.supervise(owner, task, held, started, move |cancel| {
                watch.run(file, send, cancel, deadline)
            });
            return Ok(());
        }
        let err = file.try_clone().map_err(text)?;
        let stdout = if task.on_line.is_some() {
            Stdio::piped()
        } else {
            Stdio::from(file.try_clone().map_err(text)?)
        };
        let (argv, script) = interpreter::startable(&shell.argv).map_err(text)?;
        let (mut child, tree) = command(&argv, &shell.cwd)
            .and_then(|mut command| {
                tree::spawn(
                    command
                        .stdin(Stdio::null())
                        .stdout(stdout)
                        .stderr(Stdio::from(err)),
                )
            })
            .map_err(text)?;
        let job = Job::new(&task.job, BACKGROUND).with_detail(json!({
            "command": shell.argv, "cwd": shell.cwd,
            "output": task.output.to_string_lossy(),
        }));
        if let Err(error) = start_job(&owner, job, Some(child.id())) {
            tree.stop(&mut child);
            return Err(text(error));
        }
        let reader = task.on_line.take().and_then(|send| {
            child
                .stdout
                .take()
                .map(|pipe| thread::spawn(move || stream_lines(pipe, file, send)))
        });
        self.supervise(owner, task, held, started, move |cancel| {
            let exit = loop {
                let over = match child.try_wait() {
                    Ok(Some(status)) => break Exit::Ended(status.code()),
                    Ok(None) if cancel.try_recv().is_ok() => Exit::Stopped,
                    Ok(None) if Instant::now() >= deadline => Exit::TimedOut,
                    Ok(None) => {
                        thread::sleep(Duration::from_millis(50));
                        continue;
                    }
                    Err(_) => break Exit::Ended(None),
                };
                tree.stop(&mut child);
                let _ = child.wait();
                break over;
            };
            drop(script);
            if let Some(reader) = reader {
                let drain = Instant::now() + DRAIN;
                while !reader.is_finished() && Instant::now() < drain {
                    thread::sleep(Duration::from_millis(5));
                }
            }
            exit
        });
        Ok(())
    }
}
