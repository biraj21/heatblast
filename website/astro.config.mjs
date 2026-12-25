// @ts-check
import { defineConfig } from "astro/config";

// https://astro.build/config
export default defineConfig({
  site: "https://heatblast.dev",
  vite: {
    // The logo and the screenshot are the repo's own, from outside this folder.
    server: { fs: { allow: [".."] } },
  },
});
