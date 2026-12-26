"""Compare the editor schema with the CLI without contacting a provider."""
import json
import os
from pathlib import Path
import subprocess
import tempfile

from jsonschema import Draft202012Validator

root = Path(__file__).resolve().parents[1]
schema = json.loads((root / "docs/config.schema.json").read_text())
Draft202012Validator.check_schema(schema)
validator = Draft202012Validator(schema)
provider = dict(protocol="responses", baseUrl="https://example.org/v1", contextWindow=8192)
cases = [
    ({}, True),
    *[(dict(shellLogRetentionDays=value), valid) for value, valid in
      [(None, True), (1, True), (36500, True), (0, False), (36501, False), ("7", False)]],
    (dict(providers=dict(local=provider)), True),
    (dict(compaction=dict(threshold=100, keepTurns=0)), True),
    (dict(tools=dict(disabled=["shell", "execute"])), True),
    (dict(compaction=dict(model="local/org/model")), True),
    (dict(compaction=dict(model="missing-slash")), False),
    (dict(compaction=dict(threshold=101)), False),
    (dict(compaction=dict(keepTurns=-1)), False),
    (dict(tools=dict(disabled=["external"])), False),
    (dict(tools=dict(disabled="shell")), False),
    (dict(tools=dict(privateField=True)), False),
    (dict(mcp=[]), False),
]
for key, value in [("contextWindow", "8192"), ("contextWindow", 0), ("inputLimit", 128),
                   ("stream", 1), ("imageInput", "true"), ("protocol", ""),
                   ("baseUrl", "https://user:secret@example.org")]:
    cases.append((dict(providers=dict(local={**provider, key: value})), False))

with tempfile.TemporaryDirectory() as tmp:
    home = Path(tmp, "home")
    work = Path(tmp, "project")
    for folder in (home, work):
        (folder / ".octoii").mkdir(parents=True)
    for folder, source in ((home, "user"), (work, "project")):
        path = folder / ".octoii/config.json"
        for config, valid in cases:
            assert validator.is_valid(config) == valid, config
            # The editor schema describes the union of the two layers.
            if source == "project" and "shellLogRetentionDays" in config:
                valid = False
            path.write_text(json.dumps(config))
            # Omit the primary model so valid configurations stop before transport.
            result = subprocess.run([root / "zig-out/bin/octoii", "-p", "--json", "test"],
                                    cwd=work, env={**os.environ, "HOME": str(home)}, input="",
                                    text=True, capture_output=True, timeout=5)
            assert result.returncode == 2, result
            event = json.loads(result.stdout)
            assert event["type"] == "result" and event["status"] == "failed", event
            assert (event["code"] == "ModelRequired") == valid, (config, event)
            if not valid:
                assert source + " config at " in event["text"], event
                assert "secret" not in result.stdout + result.stderr, result
        path.unlink()
print(f"Checked {len(cases)} schema cases and both native configuration layers")
