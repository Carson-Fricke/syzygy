use super::*;

impl Claude {
    /// Upload each stored file the history refers to that has no upload
    /// lasting past `until`, and remember the upload. A file that fails to
    /// upload is sent inline.
    pub(super) fn upload_files(&self, history: &[ModelItem], options: &RequestOptions, until: u64) {
        let (Some(files), Some(lifetime)) = (&options.files, self.settings.file_lifetime) else {
            return;
        };
        let lifetime = lifetime.clamp(Duration::from_secs(3600), Duration::from_secs(7_776_000));
        for file in stored_files(history) {
            let Some(kind) = kind(&file.media_type) else {
                continue;
            };
            if files.uploaded(&self.connection, file, until).is_some() {
                continue;
            }
            let expires = now().saturating_add(millis(lifetime));
            if let Some(id) = self.upload(files, file, kind, lifetime, options) {
                let upload = Uploaded {
                    id,
                    expires: Some(expires),
                };
                files.record_upload(&self.connection, file, &upload);
            }
        }
    }

    /// Upload one file; `None` if it could not be.
    fn upload(
        &self,
        files: &Files,
        file: &FileRef,
        kind: Kind,
        lifetime: Duration,
        options: &RequestOptions,
    ) -> Option<String> {
        let bytes = files.read(file).ok()?;
        // A text document is read as plain text whatever its text type.
        let media_type = match kind {
            Kind::Text => "text/plain",
            Kind::Image | Kind::Pdf => file.media_type.as_str(),
        };
        let name = file.name.clone().unwrap_or_else(|| {
            match kind {
                Kind::Image => "image",
                Kind::Pdf => "document.pdf",
                Kind::Text => "document.txt",
            }
            .to_owned()
        });
        multipart::Part::bytes(Vec::new())
            .mime_str(media_type)
            .ok()?;
        let form = || {
            let part = multipart::Part::bytes(bytes.clone())
                .file_name(name.clone())
                .mime_str(media_type)
                .expect("the media type was checked");
            multipart::Form::new()
                .part("file", part)
                .text("expires_in_seconds", lifetime.as_secs().to_string())
        };
        let response = match &self.auth {
            Authentication::ApiKey { uploads, .. } => {
                let build = || uploads.post(self.files.clone()).multipart(form());
                deliver(build, options.cancellation.as_ref(), LABEL).ok()?
            }
            // IMPORTANT PRODUCTION CODE - do not modify without explicitly asking the user
            Authentication::Subscription(subscription) => {
                let token = subscription.bearer().ok()?;
                let client = self.subscription_client(&token, true).ok()?;
                let build = || client.post(self.files.clone()).multipart(form());
                deliver(build, options.cancellation.as_ref(), LABEL).ok()?
            }
        };
        if !response.status().is_success() {
            return None;
        }
        let body: Value = serde_json::from_reader(response.take(1024 * 1024)).ok()?;
        body["id"]
            .as_str()
            .filter(|id| !id.is_empty())
            .map(str::to_owned)
    }
}
