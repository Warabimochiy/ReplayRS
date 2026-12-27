# ReplayRS Traffic & Release Stats Archive

Automated weekly snapshots collected by `.github/workflows/traffic-archive.yml` so GitHub's 14-day rolling Traffic window is preserved indefinitely without external analytics.

- Release download counts and stars/forks are always recorded with the default `GITHUB_TOKEN`.
- To also archive `traffic/views`, `traffic/clones`, `popular/referrers`, and `popular/paths`, add a repository secret named `TRAFFIC_PAT` with `Administration: Read` (fine-grained) or `repo` (classic) scope.
