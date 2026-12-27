# Examples

| Example | Shows |
| --- | --- |
| [own-hand](own-hand) | A hand of your own in Python, with a capability `mensor hand` lacks. |
| [image-hand](image-hand) | A hand whose results carry images, which the model is shown. |
| [docker](docker) | A host and hands for two minds in containers, each mind's hands with a token for it alone. Postgres if you like. |
| [opencode](opencode) | opencode 2 as a hand, taking the mind for its model. A demo. |

The Python ones run with [uv](https://docs.astral.sh/uv/), which installs
what they need. Run each from the root of this repo.

The Cloudflare worker, a mind and its hand as one Durable Object, is
[`crates/cloudflare`](../crates/cloudflare), deployed as
[docs/cloudflare.md](../docs/cloudflare.md) says.
