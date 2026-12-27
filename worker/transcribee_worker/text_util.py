#!/usr/bin/env python3

from math import ceil


PUNCT_CHARS = [","]


# this splits a list of atoms into multiple parts
# num_splits gives the number of splits of perform -> num_splits = 1 means one split
# is performed and two parts are returned
# this finds the way to split the list of atoms into parts that are as similar in length as possible
# (without breaking up the atoms itself)
# TODO: make punct_bonus configurable
def reflow_text(atoms, num_splits, search_width=3, punct_bonus=15):
    if len(atoms) < (num_splits * search_width):
        return [atoms], None

    # Prevent excessive searching
    if search_width**num_splits > 1000:
        search_width = 0

    def atoms_text_length(atoms):
        return len("".join(a.text for a in atoms))

    atom_length = atoms_text_length(atoms)

    target_length = int(ceil(atom_length / (num_splits + 1)))

    def split(atoms, num_splits):
        if num_splits == 0:
            yield [atoms]
            return

        for i, atom in enumerate(atoms):
            if atoms_text_length(atoms[:i]) >= target_length:
                # this is the main idea: iteratively split, either too early
                # or too late. Generate canidates from that and rank them
                # to find the best. This could be done in a dynamic programming way
                # to make it faster, but this is fast enough for our cases.
                # If scoring is more advanced, change this to consider more canidates

                # search width determines how many canidates around the "ideal" split point we generate

                if search_width > 0:
                    # the before splits:
                    split_point_start = max(0, i - search_width)
                    split_point_stop = i
                    for split_point in range(split_point_start, split_point_stop):
                        for sub_split in split(atoms[split_point:], num_splits - 1):
                            yield [atoms[:split_point]] + sub_split

                    # the after splits:
                    split_point_start = i
                    split_point_stop = i + search_width
                    for split_point in range(split_point_start, split_point_stop):
                        for sub_split in split(atoms[split_point:], num_splits - 1):
                            yield [atoms[:split_point]] + sub_split
                else:
                    split_point = i
                    for sub_split in split(atoms[split_point:], num_splits - 1):
                        yield [atoms[:split_point]] + sub_split

                break

    splits = list(split(atoms, num_splits))
    text_splits = []
    for canidate in splits:
        lines = []
        for line in canidate:
            lines.append("".join(a.text for a in line).strip())

        text_splits.append(lines)

    def score_canidate(canidate):
        # print("scoring canidate", canidate)
        mean_length = sum(len(line) for line in canidate) / len(canidate)
        # print("mean_length", mean_length)
        error = 0
        for line in canidate:
            # print(f"len(line) = {len(line)}, mean_length = {mean_length}")
            error += abs(len(line) - mean_length)
            if len(line.strip()) > 0:
                if line.strip()[-1] in PUNCT_CHARS:
                    error -= punct_bonus
        # print(f"error = {error}")

        return error

    scores = [score_canidate(c) for c in text_splits]
    # print("reflow scores:", scores)

    best = scores.index(min(scores))

    return splits[best], text_splits[best]
