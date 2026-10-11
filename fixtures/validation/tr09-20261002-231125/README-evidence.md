# TR-09 evidence — what is here and what is not

Committed: every file under 2 MB — `analysis.txt`, `progress.txt`, the
preflight, each run's summaries, SDPs, stats lines and machine notes.
Not committed (249 MB in all): the per-second `top.txt` captures (58 MB
each for runs F and G), the walls' and viewer's full JSONL logs and the
TX logs. They stay on prawnstar's disk in this folder;
`bash scripts/tr07-jumbo-runs.sh --analyze <folder>` rebuilds the tables
from them. The 2026-10-03 push of the whole folder was removed from
GitHub's history on 2026-10-11 by the owner.
