# Next-step decider (experiment)

Predicts Freefall's next command from the task, the app, the last three commands
and the accessibility elements, with a probability. Laya's multilingual encoder
(mmBERT-base, Apache-2.0) scores every candidate in one pass.

1. `build_data.py`: GUI-360 (MIT, Windows Office, UIA controls), OSWorld runs from
   REXX-NEW/computer-use (Apache-2.0, Ubuntu AT-SPI) and own runs
   (`~/.freefall/training`) -> `~/.freefall/decider/data`.
2. `train.py`: one epoch, ~22 min on an RTX 4070 Ti, ~5 GB VRAM (embeddings frozen).
3. `eval_laya.py`: untrained Laya on the same steps, for comparison.
4. `own_runs.py`: leave-one-task-out fine-tune on own Freefall runs.

Results 2026-12-16 (top-1 = best candidate is the real next command):

| test set | steps | trained ranker | statistics | Laya untrained | p>=0.9: share / correct |
|---|---|---|---|---|---|
| GUI-360 Office | 5,216 | 61 % | 43 % | 2 % | 25 % / 95 % |
| OSWorld Ubuntu | 351 | 41 % | 29 % | 0 % | 11 % / 100 % |
| own calculator runs | 162 | 9 % | 2 % | 0 % | 0 % |
| own runs, other tasks fine-tuned | 162 | 31 % | | | overconfident |
