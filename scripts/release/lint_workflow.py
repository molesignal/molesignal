#!/usr/bin/env python3
# SPDX-License-Identifier: Apache-2.0
# Copyright (c) 2026 MoleSignal Authors
"""Offline wiring checks of a GitHub Actions workflow, for rehearsing a release locally.

    lint_workflow.py .github/workflows/release.yml

Needs `yq` (v4) to read the YAML. It checks what a typo would break only once the
workflow runs on a tag: every `needs` names a job; `needs.<job>.outputs.<name>` is a
declared output of a direct dependency; `steps.<id>` exists earlier in the same job;
`matrix.<key>` is a key of that job's matrix; and every download-artifact name or
pattern matches an artifact some job uploads. It does not replace actionlint.
"""

import fnmatch
import itertools
import json
import re
import subprocess
import sys
from pathlib import Path

EXPRESSION = re.compile(r"\$\{\{\s*(.*?)\s*\}\}")


def load(path: Path) -> dict:
    try:
        output = subprocess.run(["yq", "-o=json", ".", str(path)], capture_output=True, text=True, check=True)
    except FileNotFoundError:
        raise SystemExit("yq (v4) is needed to read the workflow")
    except subprocess.CalledProcessError as error:
        raise SystemExit(f"{path}: not valid YAML\n{error.stderr}")
    return json.loads(output.stdout)


def _strings(node):
    if isinstance(node, str):
        yield node
    elif isinstance(node, dict):
        for value in node.values():
            yield from _strings(value)
    elif isinstance(node, list):
        for value in node:
            yield from _strings(value)


def _needs(job: dict) -> list[str]:
    needs = job.get("needs", [])
    return [needs] if isinstance(needs, str) else list(needs)


def _matrix_rows(job: dict) -> list[dict]:
    matrix = job.get("strategy", {}).get("matrix", {})
    axes = {key: value for key, value in matrix.items() if key not in ("include", "exclude")}
    rows = [dict(zip(axes, combo)) for combo in itertools.product(*axes.values())] if axes else []
    return rows + list(matrix.get("include", [])) or [{}]


def _expand(text: str, row: dict) -> str:
    """An artifact name with run-specific values fixed and matrix values filled in."""

    def value(match: re.Match) -> str:
        expression = match.group(1)
        if expression.startswith("matrix."):
            return str(row.get(expression.removeprefix("matrix."), "*"))
        return {"github.run_id": "RUN", "github.ref_name": "TAG"}.get(expression, "*")

    return EXPRESSION.sub(value, text)


def check(workflow: dict) -> list[str]:
    jobs = workflow.get("jobs", {})
    problems = []
    uploads, downloads = [], []

    for name, job in jobs.items():
        needs = _needs(job)
        problems += [f"{name}: needs unknown job {need!r}" for need in needs if need not in jobs]
        rows = _matrix_rows(job)
        matrix_keys = set().union(*rows)
        step_ids = set()

        for index, step in enumerate(job.get("steps", [])):
            where = f"{name} step {step.get('name') or step.get('uses') or index + 1}"
            for text in _strings(step):
                for expression in EXPRESSION.findall(text):
                    for dep, output in re.findall(r"needs\.([\w-]+)\.outputs\.([\w-]+)", expression):
                        if dep not in needs:
                            problems.append(f"{where}: reads needs.{dep} but {name} does not need it")
                        elif output not in jobs.get(dep, {}).get("outputs", {}):
                            problems.append(f"{where}: {dep} has no output {output!r}")
                    for step_id in re.findall(r"steps\.([\w-]+)\.", expression):
                        if step_id not in step_ids:
                            problems.append(f"{where}: no earlier step with id {step_id!r}")
                    for key in re.findall(r"matrix\.([\w-]+)", expression):
                        if key not in matrix_keys:
                            problems.append(f"{where}: matrix has no key {key!r}")
            if "id" in step:
                step_ids.add(step["id"])

            uses = step.get("uses", "")
            with_ = step.get("with", {})
            if uses.startswith("actions/upload-artifact@"):
                uploads += [_expand(with_.get("name", "artifact"), row) for row in rows]
            elif uses.startswith("actions/download-artifact@"):
                downloads += [(where, _expand(with_.get("name") or with_.get("pattern", "*"), row)) for row in rows]

        for output, text in job.get("outputs", {}).items():
            for step_id in re.findall(r"steps\.([\w-]+)\.", text):
                if step_id not in step_ids:
                    problems.append(f"{name}: output {output!r} reads unknown step {step_id!r}")

    for where, pattern in downloads:
        if not any(fnmatch.fnmatchcase(upload, pattern) for upload in uploads):
            problems.append(f"{where}: no uploaded artifact matches {pattern!r}")
    return problems


def main() -> int:
    if len(sys.argv) != 2:
        print(__doc__, file=sys.stderr)
        return 2

    path = Path(sys.argv[1])
    workflow = load(path)
    problems = check(workflow)
    for problem in problems:
        print(f"error: {problem}", file=sys.stderr)
    if problems:
        return 1

    secrets = sorted({s for text in _strings(workflow) for s in re.findall(r"secrets\.(\w+)", text)})
    print(f"{path}: {len(workflow.get('jobs', {}))} jobs wired consistently; secrets used: {', '.join(secrets)}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
