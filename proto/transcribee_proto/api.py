from __future__ import annotations

import enum
from typing import Literal, Optional
from uuid import UUID

from pydantic import BaseModel


class TaskType(str, enum.Enum):
    IDENTIFY_SPEAKERS = "IDENTIFY_SPEAKERS"
    TRANSCRIBE = "TRANSCRIBE"
    REENCODE = "REENCODE"
    EXPORT = "EXPORT"
    SUBTITLE_REFLOW = "SUBTITLE_REFLOW"


class BaseDocumentMedia(BaseModel):
    tags: list[str]


class RemoteDocumentMedia(BaseDocumentMedia):
    url: str
    content_type: str


class LocalDocumentMedia(BaseDocumentMedia):
    path: str


DocumentMedia = LocalDocumentMedia | RemoteDocumentMedia


class Document(BaseModel):
    id: UUID
    name: str
    created_at: str
    changed_at: str
    media_files: list[DocumentMedia]


class RemoteDocument(BaseModel):
    id: UUID
    name: str
    created_at: str
    changed_at: str
    media_files: list[RemoteDocumentMedia]


class DocumentWithAccessInfo(RemoteDocument):
    can_write: bool
    has_full_access: bool


class TaskBase(BaseModel):
    id: UUID
    document: Document
    task_type: TaskType


class SpeakerIdentificationTaskParameters(BaseModel):
    number_of_speakers: int | None = None


class SpeakerIdentificationTask(TaskBase):
    task_type: Literal[  # pyright: ignore reportIncompatibleVariableOverride
        TaskType.IDENTIFY_SPEAKERS
    ] = TaskType.IDENTIFY_SPEAKERS
    task_parameters: SpeakerIdentificationTaskParameters


class TranscribeTaskParameters(BaseModel):
    lang: str
    model: str


class ExportFormat(str, enum.Enum):
    VTT = "VTT"
    SRT = "SRT"


class ExportTaskParameters(BaseModel):
    format: ExportFormat
    include_speaker_names: bool
    include_word_timing: bool
    max_line_length: int | None = None


class ReencodeTaskParameters(BaseModel):
    profiles: list[str]
    audio_for_video: bool
    generate_waveform: bool = False
    output_dir: str | None = None


class SubtitleReflowTaskParameters(BaseModel):
    ...


class TranscribeTask(TaskBase):
    task_type: Literal[  # pyright: ignore reportIncompatibleVariableOverride
        TaskType.TRANSCRIBE
    ] = TaskType.TRANSCRIBE
    task_parameters: TranscribeTaskParameters


class ReencodeTask(TaskBase):
    task_type: Literal[  # pyright: ignore reportIncompatibleVariableOverride
        TaskType.REENCODE
    ] = TaskType.REENCODE
    task_parameters: ReencodeTaskParameters


class ExportTask(TaskBase):
    task_type: Literal[  # pyright: ignore reportIncompatibleVariableOverride
        TaskType.EXPORT
    ] = TaskType.EXPORT
    task_parameters: ExportTaskParameters


class SubtitleReflowTask(TaskBase):
    task_type: Literal[  # pyright: ignore reportIncompatibleVariableOverride
        TaskType.SUBTITLE_REFLOW
    ] = TaskType.SUBTITLE_REFLOW
    task_parameters: SubtitleReflowTaskParameters


AssignedTask = SpeakerIdentificationTask | TranscribeTask | ReencodeTask | ExportTask | SubtitleReflowTask


class LoginResponse(BaseModel):
    token: str


class KeepaliveBody(BaseModel):
    progress: Optional[float] = None
