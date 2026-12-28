#!/usr/bin/env python3

import enum
import re
import sys
from math import ceil
from pathlib import Path
from typing import Mapping

import automerge
from pydantic import BaseModel
from transcribee_proto.document import (
    Atom,
    Document,
    Paragraph,
)
from transcribee_proto.document import (
    Document as EditorDocument,
)
from .text_util import reflow_text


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


class ReflowSettings(BaseModel):
    max_line_length: int
    maximum_rows: int
    min_line_length: int

    pack_paragraphs: bool
    max_pack_gap: float

    # maximum len, if we would have to split a into multiple lines
    @property
    def max_line_length_no_split(self) -> int:
        return self.max_line_length + self.min_line_length


# splits multi word atoms into atoms of subwords
# this does not try to do anything with the timestamps
# so do not expect the split up atoms to have any useable timestamps
def split_atoms(atoms):
    result = []
    for atom in atoms:
        parts = re.split("( )", atom.text)
        for part in parts:
            if len(part) > 0:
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


def emit_paragraph(
    tx, speaker: str | None, pars: list[Paragraph], config: ReflowSettings
):
    for par in pars:
        ensure_trailing_space(par)

    atoms = sum((split_atoms(par.children) for par in pars), start=[])
    if len(atoms) == 0:
        return

    # TODO(multilang): assert these are all the same lang?
    lang = pars[0].lang

    val = Paragraph(speaker=speaker, children=atoms, lang=lang).model_dump()
    normalize_for_automerge(val)
    tx.children.append(val)


# TODO: connect reflow settings to API
def subtitle_reflow(tx) -> automerge.Document:
    doc = EditorDocument.model_validate(automerge.dump(tx))
    # reset children of the document. We will incrementally append them all again.
    tx.children = []
    config = ReflowSettings(
        pack_paragraphs=True, min_line_length=10, max_line_length=42, maximum_rows=2,
        max_pack_gap = 1
    )

    assert doc.speaker_names is not None

    speakers = [get_speaker_name(p.speaker, doc.speaker_names) for p in doc.children]
    speaker_changes = [True] + [a != b for a, b in zip(speakers[1:], speakers[:-1])]

    character_limit_pack = config.maximum_rows * config.max_line_length
    # prefer generating a slightly longer than max paragraph over
    # generating a paragraph with allowed length and a very short paragraph
    character_limit_single = character_limit_pack + config.min_line_length

    last_speaker = None
    pars: list[Paragraph] = []

    def par_len(pars):
        return sum(len(p.text()) for p in pars)

    for speaker_change, par in zip(speaker_changes, doc.children):
        speaker = par.speaker
        if len(par.children) == 0:
            continue

        this_par_len = len(par.text())
        can_pack = config.pack_paragraphs and not speaker_change
        if can_pack and len(pars) != 0:
            if (par.start() - pars[-1].end()) > config.max_pack_gap:
                print("found large gap, not packing")
                can_pack = False

        # can pack and previous wanted to pack with us
        if can_pack and len(pars) != 0:
            fits = par_len(pars) + this_par_len < character_limit_pack
            if fits:
                pars.append(par)
                continue

        # here we are done packing with the previous one, flush any remaining...
        if len(pars) != 0:
            emit_paragraph(tx, last_speaker, pars, config)
            pars = []

        # investigate the current paragraph. try packing with the next if we are below the limit
        if this_par_len < character_limit_pack:
            pars.append(par)
        # if we are only slightly above the cue limit, emit this as a single paragraph
        elif this_par_len < character_limit_single:
            emit_paragraph(tx, speaker, [par], config)
        else:
            # we are so far over the limit that we need to split this into multiple paragraphs
            # we do this by reflowing it into the appropriate amount of paragraphs
            num_splits = int(ceil(len(par.text()) / character_limit_pack))
            do_print = False
            if "," in par.text():
                do_print = True
                print(
                    "reflowing paragraph, num_splits:", num_splits, "text =", par.text()
                )
            split_pars, _ = reflow_text(par.children, num_splits - 1)
            for split_par in split_pars:
                split_par = Paragraph(children=split_par, lang=par.lang)
                if do_print:
                    print("reflowed_into: ", split_par.text())
                emit_paragraph(tx, speaker, [split_par], config)

        last_speaker = speaker


if __name__ == "__main__":
    automerge_doc = automerge.load(Path(sys.argv[1]).read_bytes())

    def dump_doc(automerge_doc):
        doc = EditorDocument.model_validate(automerge.dump(automerge_doc))
        assert doc.speaker_names is not None
        for par in doc.children:
            print(get_speaker_name(par.speaker, doc.speaker_names), ":", f"{par.start():6.2f}", "--", f"{par.end():6.2f}", ":", par.text())

    print("before:")
    dump_doc(automerge_doc)

    with automerge.transaction(automerge_doc, "Reflow for subtitles") as tx:
        subtitle_reflow(tx)

    print("after:")
    dump_doc(automerge_doc)

    if len(sys.argv) > 2:
        Path(sys.argv[2]).write_bytes(automerge.save(automerge_doc))
