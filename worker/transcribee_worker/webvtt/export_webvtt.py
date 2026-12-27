import enum
import re
import sys
from math import ceil
from pathlib import Path
from typing import Mapping

from pydantic import BaseModel
from transcribee_proto.document import (
    Atom,
    Document,
    Paragraph,
)
from transcribee_proto.document import (
    Document as EditorDocument,
)

from .webvtt_writer import VttCue, WebVtt, escape_vtt_string
from ..text_util import reflow_text


def get_speaker_name(
    speaker: str | None,
    speaker_names: Mapping[str, str],
) -> str:
    if speaker is None:
        return "Unknown Speaker"
    else:
        try:
            return speaker_names[speaker]
        except KeyError:
            return f"Unnamed Speaker {speaker}"


class VoicePlacement(str, enum.Enum):
    NONE = "NONE"
    ALL = "ALL"
    ON_CHANGE = "ON_CHANGE"


class VoiceFormat(str, enum.Enum):
    TAG = "TAG"
    FIRST = "FIRST"
    FULL = "FULL"


class VoiceOptions(BaseModel):
    format: VoiceFormat
    placement: VoicePlacement


class ExportSettings(BaseModel):
    voice: VoiceOptions
    include_word_timings: bool

    max_line_length: int
    maximum_rows: int
    min_line_length: int


def format_speaker(name, format: VoiceFormat):
    match format:
        case VoiceFormat.TAG:
            return f"<v {name}>"
        case VoiceFormat.FIRST:
            return name.split()[0] + ": "
        case VoiceFormat.FULL:
            return name + ": "


# splits multi word atoms into atoms of subwords
# this does not try to do anything with the timestamps
# so do not expect the split up atoms to have any useable timestamps
def split_atoms(atoms):
    result = []
    for atom in atoms:
        parts = re.split("( )", atom.text)
        for part in parts:
            result.append(
                Atom(
                    text=part,
                    start=atom.start,
                    end=atom.end,
                    conf=atom.conf,
                    conf_ts=atom.conf_ts,
                )
            )

    return result


def ensure_trailing_space(par: Paragraph):
    if not par.children:
        return

    last_child = par.children[-1]
    if not last_child.text.endswith(" "):
        last_child.text += " "


def emit_cue(vtt, speaker_prefix: str | None, pars: list[Paragraph], config):
    for par in pars:
        ensure_trailing_space(par)

    atoms = sum((split_atoms(par.children) for par in pars), start=[])
    if len(atoms) == 0:
        return

    start = min(atom.start for atom in atoms)
    end = max(atom.end for atom in atoms)
    if end <= start:
        end = start + 0.02

    if speaker_prefix is not None:
        atoms = [
            Atom(
                text=speaker_prefix,
                start=start,
                end=start,
                conf=1.0,
                conf_ts=0.0,
            )
        ] + atoms

    payload_length = len("".join(a.text for a in atoms))
    if payload_length < (config.max_line_length + config.min_line_length):
        target_splits = 1
    else:
        target_splits = config.maximum_rows

    _, lines = reflow_text(atoms, target_splits - 1)

    payload = "\n".join(lines)

    vtt.add(
        VttCue(
            start_time=start,
            end_time=end,
            payload=payload,
            payload_escaped=True,
        )
    )


# TODO: connect export settings to API
def generate_web_vtt(
    doc: Document,
    include_speaker_names: bool,
    include_word_timing: bool,
    max_line_length: int | None,
) -> WebVtt:
    config = ExportSettings(
        voice=VoiceOptions(
            format=VoiceFormat.FIRST,
            placement=VoicePlacement.ON_CHANGE,
        ),
        min_line_length=10,
        max_line_length=42,
        maximum_rows=2,
        include_word_timings=False,
    )

    vtt = WebVtt(
        "This file was generated using transcribee."
        " Find out more at https://github.com/bugbakery/transcribee"
    )

    assert doc.speaker_names is not None

    speakers = [
        format_speaker(
            escape_vtt_string(get_speaker_name(p.speaker, doc.speaker_names)),
            config.voice.format,
        )
        for p in doc.children
    ]
    speaker_changes = [True] + [a != b for a, b in zip(speakers[1:], speakers[:-1])]

    character_limit_pack = config.maximum_rows * config.max_line_length
    character_limit_single = character_limit_pack + config.min_line_length

    pars: list[Paragraph] = []

    def par_len(pars):
        return sum(len(p.text()) for p in pars)

    for speaker, speaker_change, par in zip(speakers, speaker_changes, doc.children):
        match config.voice.placement:
            case VoicePlacement.NONE:
                speaker = ""
            case VoicePlacement.ON_CHANGE:
                if not speaker_change:
                    speaker = ""
            case VoicePlacement.ALL:
                pass

        if len(par.children) == 0:
            continue

        emit_cue(vtt, speaker, [par], config)

    return vtt


if __name__ == "__main__":
    import automerge

    doc = automerge.load(Path(sys.argv[1]).read_bytes())

    res = generate_web_vtt(
        EditorDocument.model_validate(automerge.dump(doc)), True, False, 42
    ).to_string()
    print(res)
