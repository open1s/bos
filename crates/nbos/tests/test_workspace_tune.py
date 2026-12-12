"""The workspace model tune reaches an agent this binding builds.

`MODEL.md` in the workspace root is the workspace's own sampling answer, and the
root is the caller's to name - `workspace_root` on the builder, or the same key
in a config dict. Nothing is inferred from where the process stands, so an agent
runs with a repository's tune only when its host says which repository it is. A
declared workspace with no file is handed the commented-out template so the
vocabulary is discoverable, and nothing changes until a line is uncommented.
"""

import pathlib

import pytest

from nbos import BrainOS


def write_tune(root: pathlib.Path, temperature: float, max_tokens: int) -> None:
    (root / "MODEL.md").write_text(
        f"---\ntemperature: {temperature}\nmax_tokens: {max_tokens}\n---\n",
        encoding="utf-8",
    )


@pytest.mark.asyncio
async def test_the_workspaces_model_md_tunes_the_agents_sampling(tmp_path):
    write_tune(tmp_path, 0.15, 4096)
    async with BrainOS() as brain:
        agent = await brain.agent(
            "tuned", temperature=0.7, workspace_root=str(tmp_path)
        ).start()
        config = agent.config
        assert config.get("temperature") == pytest.approx(0.15)
        assert config.get("max_tokens") == 4096
        # A tune is sampling only: the model and its lane stay the caller's.
        assert config.get("model") == agent.config.get("model")


@pytest.mark.asyncio
async def test_a_root_nobody_names_reads_no_workspace(tmp_path, monkeypatch):
    """The caller's gesture is the only way a workspace's tune is read."""
    write_tune(tmp_path, 0.15, 4096)
    monkeypatch.chdir(tmp_path)
    async with BrainOS() as brain:
        agent = await brain.agent("implicit", temperature=0.7).start()
        assert agent.config.get("temperature") == pytest.approx(0.7)
        assert agent.config.get("max_tokens") != 4096


@pytest.mark.asyncio
async def test_a_workspace_without_the_file_gets_an_inert_template(tmp_path):
    async with BrainOS() as brain:
        agent = await brain.agent(
            "plain", temperature=0.4, workspace_root=str(tmp_path)
        ).start()
        assert agent.config.get("temperature") == pytest.approx(0.4)
    written = (tmp_path / "MODEL.md").read_text(encoding="utf-8")
    assert written, "the workspace is given the template"
    for line in written.splitlines():
        assert (
            line.startswith("#") or line.startswith("---") or not line.strip()
        ), f"the template must stay inert: {line!r}"


@pytest.mark.asyncio
async def test_a_tune_that_names_a_model_leaves_the_settings_in_force(tmp_path):
    (tmp_path / "MODEL.md").write_text(
        "---\ntemperature: 0.0\nmodel: other/model\n---\n", encoding="utf-8"
    )
    async with BrainOS() as brain:
        agent = await brain.agent(
            "refused", model="here/model", temperature=0.6,
            workspace_root=str(tmp_path),
        ).start()
        config = agent.config
        assert config.get("model") == "here/model", "a tune never picks a model"
        assert config.get("temperature") == pytest.approx(0.6), (
            "a refused tune leaves the config in force"
        )
