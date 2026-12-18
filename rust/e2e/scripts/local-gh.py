#!/usr/bin/env python3
"""Record a draft PR in the isolated desktop workspace."""
import json
import sys
from pathlib import Path

args = sys.argv[1:]
record = Path(__file__).parent.parent / "pr.json"


def option(name):
    return args[args.index(name) + 1]


if args[:2] == ["repo", "view"] and "defaultBranchRef" in args:
    print("main")
elif args[:2] == ["pr", "list"]:
    print(json.dumps([json.loads(record.read_text())] if record.exists() else []))
elif args[:2] == ["pr", "create"]:
    assert not record.exists()
    pr = {
        "url": "https://example.org/samples/pull/17",
        "number": 17,
        "state": "OPEN",
        "baseRefName": option("--base"),
        "headRefName": option("--head"),
        "isDraft": "--draft" in args,
        "title": option("--title"),
        "body": Path(option("--body-file")).read_text(),
    }
    record.write_text(json.dumps(pr))
    print(pr["url"])
else:
    sys.exit(1)
