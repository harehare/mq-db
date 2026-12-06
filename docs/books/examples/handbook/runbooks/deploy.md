---
title: Deploying
tags: [ops]
owner: sre
---

# Deploying

Deploys go out from `main` several times a day.

## Steps

1. Merge the pull request.
2. Watch the pipeline, see [the dashboard](dashboards.md).
3. Roll back with the command below if error rates climb.

```bash
deployctl rollback --to previous
```

```yaml
strategy: canary
steps: [10, 50, 100]
```
