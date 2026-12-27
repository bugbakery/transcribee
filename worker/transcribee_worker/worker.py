import asyncio
import logging
import mimetypes
import tempfile
import time
import traceback
from math import ceil
from pathlib import Path
from typing import Any, Optional
from uuid import UUID

import automerge
import numpy as np
import numpy.typing as npt
from pydantic import TypeAdapter
from requests.exceptions import HTTPError
from transcribee_proto.api import (
    AssignedTask,
    BaseDocumentMedia,
    ExportFormat,
    ExportTask,
    SubtitleReflowTask,
    LocalDocumentMedia,
    ReencodeTask,
    RemoteDocumentMedia,
    SpeakerIdentificationTask,
    TaskType,
    TranscribeTask,
)
from transcribee_proto.api import Document as ApiDocument
from transcribee_proto.document import Document as EditorDocument
from transcribee_worker.api_client import ApiClient
from transcribee_worker.config import OutputProfile, settings
from transcribee_worker.identify_speakers import identify_speakers
from transcribee_worker.reencode import (
    get_duration,
    get_video_stream,
    load_audio,
    reencode,
)
from transcribee_worker.types import ProgressCallbackType
from transcribee_worker.util import alist, async_task
from transcribee_worker.webvtt.export_webvtt import generate_web_vtt
from transcribee_worker.webvtt.webvtt_writer import SubtitleFormat
from transcribee_worker.whisper_transcribe import (
    transcribe_clean_async,
)
from transcribee_worker.reflow import subtitle_reflow as subtitle_reflow_impl


def normalize_for_automerge(value):
    def normalize_value(k, v):
        if isinstance(v, int):
            value[k] = float(v)
        if isinstance(v, str):
            value[k] = automerge.Text(v)
        else:
            normalize_for_automerge(v)

    if isinstance(value, dict):
        for k, v in value.items():
            normalize_value(k, v)
    elif isinstance(value, list):
        for i, item in enumerate(value):
            normalize_value(i, item)


def ensure_atom_invariants(doc: EditorDocument):
    prev_atom = None
    for atom in doc.iter_atoms():
        if prev_atom is not None:
            assert prev_atom.start <= atom.start, f"{prev_atom} < {atom}"
        assert (atom.start is None and atom.end is None) or (
            atom.start is not None and atom.end is not None
        )
        if atom.start:
            assert atom.start <= atom.end

        prev_atom = atom


def get_last_atom_end(doc: EditorDocument):
    for paragraph_idx in reversed(range(len(doc.children))):
        for atom_idx in reversed(range(len(doc.children[paragraph_idx].children))):
            atom = doc.children[paragraph_idx].children[atom_idx]
            if atom.end is not None:
                return atom.end

    return 0


class Worker:
    base_url: str
    token: str
    tmpdir: Optional[Path]
    task_types: list[TaskType]
    progress: Optional[float]

    def __init__(
        self,
        base_url: str,
        websocket_base_url: str,
        token: str,
        task_types: Optional[list[TaskType]] = None,
    ):
        self.api_client = ApiClient(base_url, websocket_base_url, token)
        self.tmpdir = None
        if task_types is not None:
            self.task_types = task_types
        else:
            self.task_types = [
                TaskType.IDENTIFY_SPEAKERS,
                TaskType.TRANSCRIBE,
                TaskType.REENCODE,
                TaskType.EXPORT,
            ]

    def claim_task(self) -> Optional[AssignedTask]:
        logging.debug("Asking backend for new task")
        req = self.api_client.post(
            "tasks/claim_unassigned_task/", params={"task_type": self.task_types}
        )

        return TypeAdapter(Optional[AssignedTask]).validate_json(req.text)  # type: ignore

    def _get_tmpdir(self) -> Path:
        if self.tmpdir is None:
            raise ValueError("`tmpdir` must be set")
        return self.tmpdir

    def download_media(self, media_file: RemoteDocumentMedia) -> Path:
        logging.debug(f"loading audio. {media_file=}")
        response = self.api_client.get(media_file.url)
        extension = mimetypes.guess_extension(media_file.content_type)
        path = self._get_tmpdir() / f"doc_audio{extension}"
        with open(path, "wb") as f:
            f.write(response.content)
        return path

    def find_document_audio_media_file(
        self, document: ApiDocument
    ) -> BaseDocumentMedia | None:
        logging.debug(f"Getting audio. {document=}")
        if not document.media_files:
            return
        media_file: BaseDocumentMedia = document.media_files[0]
        for mf in document.media_files:
            if "profile:mp3" in mf.tags:
                media_file = mf
                break
        return media_file

    def get_document_audio_path(self, document: ApiDocument) -> Optional[Path]:
        mf = self.find_document_audio_media_file(document)
        if not mf:
            return
        if settings.WORKER_TYPE == "web" and isinstance(mf, RemoteDocumentMedia):
            return self.download_media(mf)
        elif settings.WORKER_TYPE == "desktop" and isinstance(mf, LocalDocumentMedia):
            return Path(mf.path) if mf.path else None

    def load_document_audio(self, document: ApiDocument) -> npt.NDArray:
        document_audio = self.get_document_audio_path(document)
        if document_audio is None:
            raise ValueError(f"Document {document} has no audio attached.")
        return load_audio(document_audio)

    def keepalive(self, task_id: UUID) -> bool:
        body = self._result_data["progress"][-1]
        logging.debug(f"Sending keepalive for {task_id=}: {body=}")
        try:
            self.api_client.post(f"tasks/{task_id}/keepalive/", json=body)
        except HTTPError as e:
            if e.response is not None and e.response.status_code == 404:
                # The Task does not exist anymore and we should abort the task
                logging.info("keepalive returned 404, this means this task should end")
                return False
            else:
                logging.error(f"keepalive failed: {e}")
        return True

    async def perform_task(self, task: AssignedTask):
        logging.info(f"Running task: {task=}")

        def progress_callback(*, progress, step: Optional[str] = "", extra_data=None):
            step = f"{task.task_type}:{step}"
            self._set_progress(step, progress=progress, extra_data=extra_data)

        if task.task_type == TaskType.IDENTIFY_SPEAKERS:
            await self.identify_speakers(task, progress_callback)
        elif task.task_type == TaskType.TRANSCRIBE:
            await self.transcribe(task, progress_callback)
        elif task.task_type == TaskType.REENCODE:
            await self.reencode(task, progress_callback)
        elif task.task_type == TaskType.EXPORT:
            await self.export(task, progress_callback)
        elif task.task_type == TaskType.SUBTITLE_REFLOW:
            await self.subtitle_reflow(task, progress_callback)
        else:
            raise ValueError(f"Invalid task type: '{task.task_type}'")

        progress_callback(step="done", progress=1)

    async def transcribe(
        self, task: TranscribeTask, progress_callback: ProgressCallbackType
    ):
        audio = self.load_document_audio(task.document)

        async with self.api_client.document(task.document.id) as doc:
            async with doc.transaction("Reset Document") as d:
                if d.children is None:
                    d.children = []

                start_offset = get_last_atom_end(d)

            audio = audio[int(start_offset * settings.SAMPLE_RATE) :]

            async for paragraph in transcribe_clean_async(
                data=audio,
                sr=settings.SAMPLE_RATE,
                start_offset=start_offset,
                model_name=task.task_parameters.model,
                lang_code=(
                    task.task_parameters.lang
                    if task.task_parameters.lang != "auto"
                    else None
                ),
                progress_callback=progress_callback,
            ):
                async with doc.transaction("Automatic Transcription") as d:
                    p = paragraph.dict()
                    normalize_for_automerge(p)
                    d.children.append(p)

    async def identify_speakers(
        self, task: SpeakerIdentificationTask, progress_callback: ProgressCallbackType
    ):
        audio = self.load_document_audio(task.document)
        assert (
            task.task_parameters.number_of_speakers != 0
        )  # this would not make any sense
        assert (
            task.task_parameters.number_of_speakers != 1
        )  # this also would not make any sense

        async with self.api_client.document(task.document.id) as doc:
            async with doc.transaction("Speaker Identification") as d:
                await identify_speakers(
                    task.task_parameters.number_of_speakers, audio, d, progress_callback
                )

    async def subtitle_reflow(
        self, task: SubtitleReflowTask, progress_callback: ProgressCallbackType
    ):
        async with self.api_client.document(task.document.id) as doc:
            async with doc.transaction("") as d:
                subtitle_reflow_impl(d)

        logging.info(
            f"Marking reflow successful {task.document.id=}"
        )
        self.api_client.post(
            f"documents/{task.document.id}/add_reflow_result/?task_id={task.id}",
            json = {}
        )

    def generate_waveform_file(self, audio_path: Path, output_path: Path):
        chunk_size = 128

        data = load_audio(audio_path)

        # group by chunks
        data = np.pad(data, chunk_size)
        data.resize(int(ceil(len(data) / chunk_size)) * chunk_size)
        data = np.reshape(data, (-1, chunk_size))
        peaks = len(data)

        # chunks to peaks
        waveform = np.empty(peaks * 2)
        waveform[0::2] = np.min(data, axis=1)
        waveform[1::2] = np.max(data, axis=1)

        # normalize amplitude
        waveform /= max(abs(np.max(waveform)), abs(np.min(waveform)))

        # convert float to int16
        waveform *= 2**16 / 2 - 1
        waveform = waveform.astype(np.int16)

        # we implement BBC's audiowaveform data file format.
        # see: https://codeberg.org/chrisn/audiowaveform/src/commit/c043aed7bd78224543e238e37c38fd833fc50815/doc/DataFormat.md
        version = 2
        flags = 0  # 16-bit resolution
        sample_rate = 16000
        samples_per_pixel = chunk_size
        length = peaks
        channels = 1

        header = (
            version.to_bytes(4, signed=True, byteorder="little")
            + flags.to_bytes(4, signed=False, byteorder="little")
            + sample_rate.to_bytes(4, signed=True, byteorder="little")
            + samples_per_pixel.to_bytes(4, signed=True, byteorder="little")
            + length.to_bytes(4, signed=False, byteorder="little")
            + channels.to_bytes(4, signed=True, byteorder="little")
        )

        with output_path.open("wb") as f:
            f.write(header)
            f.write(waveform)

    async def reencode(
        self, task: ReencodeTask, progress_callback: ProgressCallbackType
    ):
        document_audio = self.get_document_audio_path(task.document)
        if document_audio is None:
            raise ValueError(
                f"Document {task.document} has no audio attached. Cannot reencode."
            )

        duration = get_duration(document_audio)
        self.set_duration(task, duration)

        if settings.WORKER_TYPE == "desktop":
            assert task.task_parameters.output_dir is not None
            output_dir = Path(task.task_parameters.output_dir)
        else:
            assert settings.WORKER_TYPE == "web"
            output_dir = self._get_tmpdir()

        if task.task_parameters.generate_waveform:
            output_path = output_dir / f"{task.document.id}_waveform"
            self.generate_waveform_file(document_audio, output_path)
            self.add_document_media_file(task, output_path, ["waveform"])

        has_video = get_video_stream(document_audio) is not None
        profiles: dict[str, OutputProfile] = {}
        for profile_name in task.task_parameters.profiles:
            profile = settings.REENCODE_PROFILES[profile_name]
            if profile is None:
                logging.warning(f"Ignoring unknown reencode profile: {profile_name}")
                continue
            if (
                profile.video is None
                and has_video
                and not task.task_parameters.audio_for_video
            ):
                # only create audio from video files when requested
                continue
            if profile.video and not has_video:
                # never reencode audio to video
                continue
            profiles[profile_name] = profile

        n_profiles = len(profiles)

        for i, (profile, parameters) in enumerate(profiles.items()):
            output_path = (
                output_dir / f"{task.document.id}_reencode_{profile.replace(':', '_')}"
            )

            def work(_):
                return reencode(
                    document_audio,
                    output_path,
                    parameters,
                    lambda progress, **kwargs: progress_callback(
                        progress=(i + progress) / n_profiles,
                        step=f"reencode_{profile}",
                        **kwargs,
                    ),
                )

            await alist(aiter(async_task(work)))

            tags = [f"profile:{profile}"]

            if parameters.video is not None:
                tags.append("video")

            loop = asyncio.get_running_loop()
            await loop.run_in_executor(
                None, self.add_document_media_file, task, output_path, tags
            )

    async def export(self, task: ExportTask, progress_callback: ProgressCallbackType):
        async with self.api_client.document(task.document.id) as doc:
            params = task.task_parameters
            res = None
            try:
                vtt = generate_web_vtt(
                    EditorDocument.model_validate(automerge.dump(doc.doc)),
                    params.include_speaker_names,
                    params.include_word_timing,
                    params.max_line_length,
                )

                if params.format == ExportFormat.VTT:
                    res = vtt.to_string(SubtitleFormat.VTT)
                elif params.format == ExportFormat.SRT:
                    res = vtt.to_string(SubtitleFormat.SRT)

                res = {"result": res}
            except ValueError as e:
                res = {"error": str(e)}

            if res is not None:
                logging.info(
                    f"Uploading document export for {task.document.id=} {res=}"
                )
                self.api_client.post(
                    f"documents/{task.document.id}/add_export_result/?task_id={task.id}",
                    json=res,
                )

    def set_duration(self, task: AssignedTask, duration: float):
        logging.debug(
            f"Setting audio duration for document {task.document.id=} {duration=}"
        )
        self.api_client.post(
            f"documents/{task.document.id}/set_duration/", json={"duration": duration}
        )

    def add_document_media_file(self, task: AssignedTask, path: Path, tags: list[str]):
        logging.debug(f"Adding document audio for document {task.document.id=}")
        if settings.WORKER_TYPE == "web":
            self.api_client.post(
                f"documents/{task.document.id}/add_media_file/",
                files={"file": open(path, "rb")},
                data=[("tags", tag) for tag in tags],
            )
        elif settings.WORKER_TYPE == "desktop":
            self.api_client.post(
                f"documents/{task.document.id}/add_media_file/",
                json={
                    "path": str(path),
                    "tags": tags,
                },
            )

    def mark_completed(self, task_id: UUID, additional_data: Optional[dict] = None):
        body = {**self._result_data}
        if additional_data is not None:
            body.update(additional_data)
        logging.debug(f"Marking task as completed {task_id=} {body=}")
        self.api_client.post(f"tasks/{task_id}/mark_completed/", json=body)

    def mark_failed(self, task_id: UUID, additional_data: Optional[dict] = None):
        body = {**self._result_data}
        if additional_data is not None:
            body.update(additional_data)
        logging.debug(f"Marking task as completed {task_id=} {body=}")
        self.api_client.post(f"tasks/{task_id}/mark_failed/", json=body)

    def _set_progress(
        self,
        step: str,
        progress: Optional[float],
        extra_data: Any = None,
    ):
        self._result_data["progress"].append(
            {
                "step": step,
                "progress": progress,
                "extra_data": extra_data,
                "timestamp": time.time(),
            }
        )

    async def run_task(self, mark_completed=True):
        task_description = self.claim_task()
        no_work = False

        if task_description is not None:
            self._result_data = {"progress": []}
            self._set_progress(f"{task_description.task_type}:initial", 0.0)
            try:
                with tempfile.TemporaryDirectory() as tmpdir:
                    self.tmpdir = Path(tmpdir)
                    asyncio_task = asyncio.create_task(
                        self.perform_task(task_description)
                    )
                    while not asyncio_task.done():
                        should_continue = self.keepalive(task_description.id)
                        if not should_continue:
                            asyncio_task.cancel()
                            logging.info("canceling task!")
                        await asyncio.sleep(1)
                    task_result = await asyncio_task
                    logging.info(f"Worker returned: {task_result=}")
                    if mark_completed:
                        self.mark_completed(
                            task_description.id, {"result": task_result}
                        )
                self.tmpdir = None
            except Exception as exc:
                logging.warning("Worker failed with exception", exc_info=exc)
                self.mark_failed(
                    task_description.id, {"exception": traceback.format_exception(exc)}
                )
        else:
            logging.debug("Got no task, not running worker")
            no_work = True

        logging.debug("run_task() done :)")
        return no_work
