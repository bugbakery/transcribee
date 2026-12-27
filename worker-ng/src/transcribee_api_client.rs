use std::{collections::HashMap, env::temp_dir, fs, io::Write};

use anyhow::{Context, Result, bail};
use futures::StreamExt;
use itertools::Itertools;
use reqwest::{Client, RequestBuilder, StatusCode, multipart::Form};
use serde::{Deserialize, Serialize};
use tokio::{net::TcpStream, task::spawn_blocking};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async};
use tracing::{Level, event};
use uuid::Uuid;

#[derive(Clone)]
pub struct TranscribeeWorkerApiClient {
    is_desktop: bool,
    client: Client,
    base_url: String,
    token: String,
}
impl TranscribeeWorkerApiClient {
    pub fn new(base_url: &str, token: &str, is_desktop: bool) -> Self {
        let client = Client::new();
        TranscribeeWorkerApiClient {
            is_desktop,
            client,
            base_url: base_url.trim_start_matches("/").to_string(),
            token: token.to_string(),
        }
    }

    pub fn is_desktop(&self) -> bool {
        self.is_desktop
    }

    pub async fn claim_unassigned_task(&self, task_types: &[TaskType]) -> Result<Option<Task>> {
        let result = self
            .post(&format!(
                "/api/v1/tasks/claim_unassigned_task/?{}",
                task_types
                    .iter()
                    .map(|ty| format!("task_type={}", serde_plain::to_string(ty).unwrap()))
                    .join("&")
            ))
            .send()
            .await?;
        let result = result.error_for_status()?;
        let json = result.json().await?;
        Ok(json)
    }

    /// returns if the task should continue
    pub async fn task_keepalive(&self, task_id: &Uuid, progress: &TaskProgress) -> bool {
        let result = self
            .post(&format!("/api/v1/tasks/{task_id}/keepalive/"))
            .json(progress)
            .send()
            .await;

        if let Ok(result) = &result
            && result.status() == StatusCode::NOT_FOUND {
                // this indicates explicitly that the task is cancelled
                // for all other errors, we assume, that the backend is just flaky
                // and ignore them (see below).
                return false;
            }

        if let Err(e) = result.and_then(|r| r.error_for_status()) {
            // we ignore if the backend behaves wieredly (is down or sth)
            event!(
                Level::ERROR,
                "error while sending keepalive for task {task_id}: {e}"
            );
        }
        true
    }

    pub async fn task_mark_completed(&self, task_id: &Uuid) -> Result<()> {
        event!(Level::INFO, "marking task {task_id} as completed");
        let result = self
            .post(&format!("/api/v1/tasks/{task_id}/mark_completed/"))
            .json(&serde_json::json!({}))
            .send()
            .await?;
        result.error_for_status()?;
        Ok(())
    }

    pub async fn task_mark_failed(&self, task_id: &Uuid) -> Result<()> {
        event!(Level::INFO, "marking task {task_id} as failed");
        let result = self
            .post(&format!("/api/v1/tasks/{task_id}/mark_failed/"))
            .json(&serde_json::json!({}))
            .send()
            .await?;
        result.error_for_status()?;
        Ok(())
    }

    pub async fn set_duration(&self, document_id: &Uuid, duration: f32) -> Result<()> {
        event!(
            Level::INFO,
            "setting duration of document {document_id} to {duration}s"
        );
        self.post(&format!("/api/v1/documents/{document_id}/set_duration/"))
            .json(&serde_json::json!({"duration": duration}))
            .send()
            .await?
            .error_for_status()?;
        Ok(())
    }

    fn post(&self, api_route: &str) -> RequestBuilder {
        event!(Level::DEBUG, "post to {api_route}");
        self.client
            .post(format!("{}{}", self.base_url, api_route))
            .header("authorization", format!("Worker {}", self.token))
    }

    pub async fn get_media(&self, m: &MediaFile) -> Result<MediaFileGuard> {
        match m {
            MediaFile::Local { path, .. } => {
                if !self.is_desktop() {
                    bail!("local files are only allowed for desktop worker!");
                }
                Ok(MediaFileGuard {
                    path: path.clone(),
                    delete_on_drop: false,
                })
            }
            MediaFile::Remote { url, .. } => {
                let filename = url
                    .rsplit_once("/")
                    .map(|(_, x)| {
                        if let Some((x, _)) = x.split_once("?") {
                            x.to_string()
                        } else {
                            x.to_string()
                        }
                    })
                    .unwrap_or_else(|| uuid::Uuid::now_v7().to_string());
                let path = temp_dir().join(filename).to_string_lossy().to_string();

                let res = reqwest::get(url).await?;
                let mut file = fs::File::create(&path)
                    .with_context(|| format!("Failed to create file '{path:?}'"))?;

                let mut stream = res.bytes_stream();
                while let Some(item) = stream.next().await {
                    let chunk = item.context("Error while downloading file")?;
                    file.write_all(&chunk)
                        .context("Error while writing to file")?;
                }

                Ok(MediaFileGuard {
                    path,
                    delete_on_drop: true,
                })
            }
        }
    }
    pub async fn add_document_media_file(
        &self,
        document_id: Uuid,
        path: String,
        tags: Vec<String>,
    ) -> Result<()> {
        event!(
            Level::INFO,
            "adding media file to document {document_id} with tags {tags:?}"
        );
        let client = self.clone();
        spawn_blocking(async move || {
            if client.is_desktop() {
                client
                    .post(&format!("/api/v1/documents/{document_id}/add_media_file/"))
                    .json(&serde_json::json!({"path": path, "tags": tags}))
                    .send()
                    .await?
                    .error_for_status()?;
            } else {
                let mut form = Form::new().file("file", path).await?;
                for tag in tags {
                    form = form.text("tags", tag);
                }

                client
                    .post(&format!("/api/v1/documents/{document_id}/add_media_file/"))
                    .multipart(form)
                    .send()
                    .await?
                    .error_for_status()?;
            }
            anyhow::Ok(())
        })
        .await?
        .await?;

        Ok(())
    }

    pub async fn get_websocket(
        &self,
        document: &Document,
    ) -> Result<WebSocketStream<MaybeTlsStream<TcpStream>>> {
        let (ws_stream, _) = connect_async(format!(
            "{}/api/v1/documents/sync/{}/?authorization={}",
            self.base_url
                .replace("http://", "ws://")
                .replace("https://", "wss://"),
            document.id,
            format_args!("Worker%20{}", self.token)
        ))
        .await?;
        Ok(ws_stream)
    }
}

pub struct MediaFileGuard {
    pub path: String,
    delete_on_drop: bool,
}
impl Drop for MediaFileGuard {
    fn drop(&mut self) {
        if self.delete_on_drop {
            fs::remove_file(&self.path).unwrap();
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct TaskProgress {
    pub step: String,
    pub progress: Option<f32>,
    pub extra_data: serde_json::Value,
    pub timestamp: chrono::DateTime<chrono::Local>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum TaskState {
    New,
    Assigned,
    Completed,
    Failed,
    Aborted,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum TaskType {
    IdentifySpeakers,
    Transcribe,
    Reencode,
    Export,
}

#[derive(Clone, Debug, Deserialize, Serialize, Default)]
pub struct TaskAttempt {
    pub progress: Option<f32>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(untagged)]
pub enum MediaFile {
    Local {
        tags: Vec<String>,
        path: String,
    },
    Remote {
        tags: Vec<String>,
        url: String,
        content_type: String,
    },
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Document {
    pub id: uuid::Uuid,
    pub name: String,
    pub created_at: chrono::DateTime<chrono::Local>,
    pub changed_at: chrono::DateTime<chrono::Local>,
    pub media_files: Vec<MediaFile>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct TranscribeTaskParameters {
    pub lang: String,
    pub model: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct IdentifySpeakersTaskParameters {
    pub number_of_speakers: Option<u32>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ReencodeTaskParameters {
    pub audio_for_video: bool,
    pub generate_waveform: Option<bool>,
    pub profiles: Vec<String>,
    pub output_dir: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(untagged)]
pub enum TaskParameters {
    NoParameters(HashMap<(), ()>),
    Transcribe(TranscribeTaskParameters),
    Reencode(ReencodeTaskParameters),
    IdentifySpeakers(IdentifySpeakersTaskParameters),
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Task {
    pub id: Uuid,
    pub task_type: TaskType,
    pub state: TaskState,
    pub dependencies: Vec<Uuid>,
    pub current_attempt: Option<TaskAttempt>,
    pub document: Document,
    pub task_parameters: TaskParameters,
}
