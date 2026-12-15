# Upstream drift, 2026-12-12

Measured 2026-12-12 against `kyutai-labs/pocket-tts` `main` at `e6d97d4`
(2026-12-06). Nothing was merged; the merge below was a trial in a throwaway
worktree.

## How far behind

The fork's `main` (`6f8b050`) lacks **27 upstream commits**. The merge base is
`91a9e96` (2026-10-31); upstream went from 3.3.0 to 4.0.1 since (RAN `git
rev-list --count origin/main..upstream/main`). Most of it is training code
(Gaussian Z RL, Muon, DDP), docs and the Python package.

## The trial merge (RAN)

`git merge --no-ff upstream/main` onto `origin/main`: **no conflicts**.

- `.github/fork/check-boundary.sh`: passes. The rule holds: outside the fork's
  paths the merged tree is upstream's.
- `.github/fork/check-ported.sh`: **fails, as designed**. `rust/src/model.rs`
  moved from blob `995930b` to `2e7a313`. The whole change is one line: the
  environment variable `KPOCKET_TTS_ERROR_WITHOUT_EOS` was renamed
  `POCKET_TTS_ERROR_WITHOUT_EOS` (#436). `synth.rs` never read either name
  (READ, grep), so porting means recording the new blob in
  `.github/fork/ported` and nothing else. `rng.rs` is unchanged, and the
  `xn-ptts` pin in `rust/Cargo.toml` did not move (only the crate's version).
- `cargo test --workspace` in `pocket-speak/`: passes, 36 engine unit tests
  (upstream's tests in the compiled-in files went from 10 to 15, all in
  `text.rs`). The 5 tests with models were skipped: `POCKET_TTS_TEST_MODELS`
  was unset. Not run: clippy, the Android build, the listening check.

## What upstream changed that matters to pocket-speak

Of the files the engine builds on (`config.rs`, `defaults.rs`, `text.rs`,
`weights.rs`, the configs, and the ported `model.rs`, `rng.rs`):

- **`text.rs`** (#411, #415, #437), compiled in as `prompt`. Only
  `prepare_text_prompt` is used, and of these changes only #437 reaches it: a
  chunk that opens with a quote or bracket now gets its first *letter*
  capitalised (`"hello," she said` becomes `"Hello," she said`). The chunking
  fixes (decimal commas, URLs and e-mail addresses, `Dr.`/`Mr.`/`e.g.`,
  closing quotes kept with their sentence) are in upstream's
  `split_into_best_sentences`, which pocket-speak does **not** use: it has its
  own chunker in `crates/engine/src/text.rs`. Upstream measured the URL and
  abbreviation rules at 11.1 to 10.2 % word error rate on `english_2026-10`.
  Porting the title and inner-period rules to the fork's `sentences()` is
  worth a look (`pocket-speak --dry-run` shows the cuts).
- **`defaults.rs`**: the predefined voices' Hugging Face revision moved from
  `a3055dc` to `0fc1853`. pocket-speak downloads from its own `models.json`
  (pinned at `a7056f5` with sha256s), so nothing changes until someone re-pins.
- **A new model, `english_2026-10_wer_rl`** (#459): `english_2026-10`
  fine-tuned with RL against an ASR model's word error rate, the same shape,
  reported as 5.90 to 4.01 % WER on hard texts (32 % fewer word errors), with
  its 27 voices re-exported. Its config is embedded by `build.rs` after a
  merge, but `pocket-speak` offers only what `models.json` pins, so using it
  takes `tools/pin-models.py` and a listening check. Given that the desk and
  the app both lose words at chunk ends, this is the upstream change most
  likely to be audible.
- Python only, no effect on the engine: #443 (with `copy_state=False` every
  chunk after the first was silent in Python's streaming), #450 (a voice of
  another model is refused on load; the fork's engine already refuses one,
  `a_voice_for_a_model_of_another_shape_is_refused`), #451 (WAV header on
  failure), #429 (`teacher_force_previous_chunk` on `serve`).
- `rust/.cargo/config.toml` and `rust-release.yml`: upstream now also releases
  x86-64-v2 binaries. pocket-speak's own `.cargo/config.toml` still targets
  v3.

## To merge (not done)

As `FORK.md` says, plus the port record:

```bash
git switch -c upstream-sync origin/main
git fetch https://github.com/kyutai-labs/pocket-tts main
git merge --no-ff FETCH_HEAD
sed -i 's/995930ba00ac0db164eb88835965aefb7dd33cf4/2e7a3137231c2ac39f928d3c6d6705c2b53109f4/' .github/fork/ported
.github/fork/check-boundary.sh && .github/fork/check-ported.sh
```
