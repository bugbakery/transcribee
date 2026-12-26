use anyhow::{Context, Result};
use futures::stream::StreamExt;
use std::{env, fs, io::Write, path::PathBuf};

pub fn models_base_path() -> String {
    let models_base_path = match env::var("MODELS_DIR") {
        Ok(models_dir) => models_dir,
        Err(_) => ".data/models/".to_string(),
    };
    fs::create_dir_all(&models_base_path).unwrap();
    models_base_path
}

pub struct RemoteModelFile {
    pub url: &'static str,
    pub name: &'static str,
    pub size: u64,
}
impl RemoteModelFile {
    pub fn is_downloaded(&self) -> bool {
        let local_path = self.local_path();
        if local_path.exists() {
            let actual_size = local_path.metadata().map(|x| x.len());
            if let Ok(actual_size) = actual_size
                && actual_size == self.size
            {
                true
            } else {
                false
            }
        } else {
            false
        }
    }

    pub async fn ensure_downloaded(
        &self,
        mut progress_callback: impl FnMut(u64, u64),
    ) -> Result<PathBuf> {
        let local_path = self.local_path();
        if local_path.exists() {
            if local_path
                .metadata()
                .with_context(|| format!("could not get length of  file {local_path:?}"))?
                .len()
                == self.size
            {
                return Ok(local_path);
            } else {
                fs::remove_file(&local_path)
                    .with_context(|| format!("could not delete file {local_path:?}"))?
            }
        }

        let res = reqwest::get(self.url).await?;
        let total_size = res
            .content_length()
            .with_context(|| format!("Failed to get content length from '{}'", self.url))?;

        let mut file = fs::File::create(&local_path)
            .with_context(|| format!("Failed to create file '{local_path:?}'"))?;

        let mut downloaded: u64 = 0;
        let mut stream = res.bytes_stream();

        while let Some(item) = stream.next().await {
            let chunk = item.context("Error while downloading file")?;
            file.write_all(&chunk)
                .context("Error while writing to file")?;
            downloaded += chunk.len() as u64;
            progress_callback(downloaded, total_size)
        }

        Ok(local_path)
    }

    fn local_path(&self) -> PathBuf {
        let base = PathBuf::from(models_base_path());
        base.join(self.name)
    }

    pub fn assume_downloaded(&self) -> String {
        let local_path = self.local_path();
        if local_path.exists() {
            let actual_size = local_path
                .metadata()
                .with_context(|| format!("could not get length of  file {local_path:?}"))
                .unwrap()
                .len();
            if actual_size == self.size {
                local_path.into_string().unwrap()
            } else {
                panic!(
                    "model file {local_path:?} exists but has the wrong size (expected: {}, found: {actual_size})",
                    self.size,
                )
            }
        } else {
            panic!("model file is not downloaded even if we assumed it is")
        }
    }
}
