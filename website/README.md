# heatblast.dev

One page, built with [Astro](https://astro.build). The logo and the screenshot
come from the repo's `assets` and `docs`, so there are no copies here.

`public/llms.txt` tells AI assistants what Heatblast is. Change it when the app
gains or loses something it lists.

```sh
pnpm install
pnpm dev     # http://localhost:4321
pnpm build   # into dist/
pnpm format  # Prettier, on everything
```

Cloudflare Workers builds and deploys it on every push to `main`, as
`wrangler.jsonc` says. The rest is in the Worker's build settings:

- Root directory: `website`
- Build command: `pnpm build`
- Deploy command: `npx wrangler deploy`
- Build watch paths: `website/*`, `assets/logo/*`,
  `docs/heatblast-ss.jpeg`
