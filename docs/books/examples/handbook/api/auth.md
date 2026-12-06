---
title: Authentication API
tags: [api, security]
owner: platform
---

# Authentication API

Clients exchange an API key for a short-lived token, similar to the [OAuth client credentials grant](https://datatracker.ietf.org/doc/html/rfc6749#section-4.4).

## Request a token

```bash
curl -X POST https://api.example.com/v1/token -H "X-Api-Key: $KEY"
```

```json
{ "token": "eyJ...", "expires_in": 3600 }
```

## Rotate keys

Keys should be rotated every 90 days. Failed requests return the codes in [Error codes](errors.md).
