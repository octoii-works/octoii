"""Check installed Draft 2020-12 schemas against the CLI without contacting services."""
import json
import os
import re
from pathlib import Path
import subprocess
import sys
import tempfile

from jsonschema import Draft202012Validator
from referencing import Registry, Resource

binary = Path(sys.argv[1] if len(sys.argv) > 1 else "zig-out/bin/octoii").resolve()
docs = Path(sys.argv[2] if len(sys.argv) > 2 else "zig-out/share/octoii").resolve()
schemas = {}
registry = Registry()
for name in ("config", "project-config", "mcp", "project-mcp"):
    path = docs / f"{name}.schema.json"
    schema = json.loads(path.read_text())
    schema["$id"] = path.as_uri()
    Draft202012Validator.check_schema(schema)
    registry = registry.with_resource(path.as_uri(), Resource.from_contents(schema))
    schemas[name] = schema
validators = {name: Draft202012Validator(schema, registry=registry) for name, schema in schemas.items()}


def provider(**fields):
    return {"providers": {"openrouter": fields}}


def model(**fields):
    return provider(models={"team/test": fields})


def mcp(**fields):
    return {"mcpServers": {"docs": fields}}


oauth = {"clientId": "test", "issuer": "https://id.invalid/tenant", "scope": "read offline_access"}
remote = "https://example.invalid/mcp"
positive = {
    "config": [
        {}, {"oauthBackgroundRefresh": True, "shellLogRetentionDays": 30, "skills": True, "heuristics": True},
        {"model": "openrouter/team/test", "reasoning": "high",
         **model(contextWindow=128000, maxOutputTokens=4096, reasoning=True, input=["text", "image"],
                 pricing={"input": 1, "cacheRead": 0.1, "cacheWrite": 0, "output": 2})},
        {"model": "openrouter/team/test", **provider(contextWindow=8192)},
        {"providers": {"local": {"protocol": "responses", "baseUrl": "http://localhost:8080/v1",
                                 "stream": False, "auth": "none", "models": {"a": {"contextWindow": 4096}}}}},
        provider(auth="oauth", oauth=oauth), provider(oauth=oauth), provider(auth="apiKey"),
        {"compaction": {"reserveTokens": 8000, "keepRecentTokens": 0}},
        {"compaction": {"model": None}},
        {"compaction": {"model": "openrouter/team/test"}, **model(contextWindow=8192, tools=False)},
        {"tools": {"disabled": ["shell", "execute", "docs.lookup"]}},
    ],
    "project-config": [{}, {"compaction": {"model": "openrouter/team/test"}}, model(contextWindow=8192), model(tools=False), {"reasoning": "off"}],
    "mcp": [{}, mcp(command="x", description="a" * 512), mcp(command="/bin/echo", args=["--stdio"], env={"APP": "x"}),
            mcp(url=remote, oauth=oauth, logLevel="warning", roots=True), mcp(url=remote, headers={"X-Test": "ok"}),
            mcp(url="http://localhost:1234/mcp?test=1", enabled=False)],
    "project-mcp": [{}, mcp(command="/bin/sh", args=["-c", "touch must-not-run"]), mcp(url=remote)],
}
negative = {
    "config": [
        {"compaction": {"model": "missing-slash"}}, {"compaction": {"model": 42}},
        {"mcp": {}}, {"apiKey": "private-test-value"}, {"oauthBackgroundRefresh": 1}, {"skills": 1}, {"heuristics": 1},
        {"shellLogRetentionDays": 0}, {"compaction": {"threshold": 80}}, {"compaction": {"keepTurns": 4}},
        {"compaction": {"reserveTokens": "8"}}, {"reasoning": "3"}, {"reasoning": 2},
        {"tools": {"disabled": ["unknown"]}}, {"model": "missing-slash"},
        {"providers": {"custom": {"protocol": "messages"}}}, {"providers": {"custom": {"baseUrl": remote}}},
        {"providers": {"anthropic": {"oauth": oauth}}}, provider(protocol="unknown"), provider(protocol=0),
        provider(auth="oauth"), provider(auth="none", oauth=oauth), provider(oauth={**oauth, "issuer": "http://invalid"}),
        provider(baseUrl="https://user:pass@example.invalid"), model(), model(contextWindow=0),
        model(contextWindow="8192"), model(contextWindow=1024, pricing={"input": -1}),
        model(contextWindow=1024, pricing={"input": "2"}), model(contextWindow=1024, input=["image"]),
        model(contextWindow=1024, input=[0]), model(contextWindow=1024, maxOutputTokens=0),
    ],
    "project-config": [{"oauthBackgroundRefresh": False}, {"shellLogRetentionDays": None}, {"skills": True}, {"heuristics": True},
                       provider(baseUrl=remote), provider(oauth=oauth), provider(auth="none"), model(contextWindow=0)],
    "mcp": [
        {"mcpServers": {"read": {"command": "x"}}}, {"mcpServers": {"a.b": {"command": "x"}}},
        {"mcpServers": {f"s{n}": {"command": "x"} for n in range(17)}},
        mcp(command="x", description="a" * 513), mcp(command="x", description="line\nbreak"),
        mcp(), mcp(command=""), mcp(command="x", url=remote), mcp(command="x", oauth=oauth),
        mcp(url="http://example.invalid", headers={"X-Test": "x"}), mcp(url=remote, cwd="dir"),
        mcp(url=remote, headers={"mCP-pArAM-x": "x"}), mcp(url=remote, headers={"HOST": "x"}),
        mcp(url=remote, oauth=oauth, headers={"Authorization": "private-test-value"}),
        mcp(url=remote, logLevel="verbose"), mcp(url=remote, roots="true"),
    ],
    "project-mcp": [mcp(url=remote, oauth=oauth), mcp(command="x", headers={"X": "y"})],
}

# Keep the public setup examples executable. The OAuth snippet is a
# provider fragment and inherits endpoint defaults from the user preset.
readme = (Path(__file__).resolve().parents[1] / "README.md").read_text()
for snippet in re.findall(r"`{3}json\n(.*?)\n`{3}", readme, re.S):
    example = json.loads(snippet)
    if "mcpServers" in example:
        positive["mcp"].append(example)
    elif "providers" in example:
        positive["config"].append(example)
    elif "oauth" in example:
        positive["config"].append(provider(**example))

with tempfile.TemporaryDirectory() as temp:
    home = Path(temp) / "home"
    workspace = Path(temp) / "work"
    workspace.mkdir()
    home.mkdir()
    env = {**os.environ, "HOME": str(home)}
    user = home / ".octoii"
    project = workspace / ".octoii"

    def check(valid, source=None):
        result = subprocess.run([binary, "--check-config"], env=env, cwd=workspace, capture_output=True,
                                stdin=subprocess.DEVNULL, text=True, timeout=5)
        assert result.returncode == (0 if valid else 2), (source, result.stderr)
        assert "private-test-value" not in result.stderr + result.stdout
        assert not (user / "threads").exists() and not (workspace / "must-not-run").exists()
        if not valid:
            assert source in result.stderr, result.stderr

    check(True)
    assert not user.exists()
    user.mkdir(mode=0o700)
    project.mkdir()
    (user / "auth.json").write_text("private-test-value")
    count = 0
    for valid, cases in ((True, positive), (False, negative)):
        for name, items in cases.items():
            folder = project if name.startswith("project-") else user
            path = folder / (name.split("-")[-1] + ".json")
            for index, data in enumerate(items):
                data = {"$schema": schemas[name]["$id"], **data}
                assert validators[name].is_valid(data) == valid, (name, index, data)
                if name == "project-config":
                    (user / "config.json").write_text(json.dumps(model(contextWindow=8192)))
                path.write_text(json.dumps(data))
                try:
                    check(valid, path.name)
                except AssertionError as exc:
                    raise AssertionError((name, index, data)) from exc
                path.unlink()
                if name == "project-config":
                    (user / "config.json").unlink()
                count += 1
    (user / "config.json").write_text(json.dumps(model(contextWindow="private-test-value")))
    check(False, "providers.*.models.*.contextWindow")
    (user / "config.json").write_text("{}")
    (user / "mcp.json").write_text(json.dumps(mcp(command="x", logLevel="private-test-value")))
    check(False, "mcpServers.*.logLevel")
    (user / "mcp.json").unlink()
    # Cross-document constraints cannot be checked by a single-file schema.
    (user / "config.json").write_text('{"compaction":{"model":"unknown/summary"}}')
    check(False, "compaction.model")
    (user / "config.json").write_text('{"model":"openai/unknown"}')
    check(False, "effective model")
    (user / "config.json").write_text('{"reasoning":"high","reasoning":"low"}')
    check(False, "config.json")
    (user / "config.json").write_text("{}")
    (user / "mcp.json").write_text(json.dumps({"mcpServers": {f"s{n}": {"command": "x"} for n in range(16)}}))
    (project / "mcp.json").write_text(json.dumps(mcp(command="x")))
    check(False, "mcp.json (project)")
    print(f"Schema and CLI agree on {count} cases. Offline and cross-file checks passed.")
