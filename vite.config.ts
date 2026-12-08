/// <reference types="vitest/config" />
import { defineConfig } from "vite";
import react, { reactCompilerPreset } from "@vitejs/plugin-react";
import babel from "@rolldown/plugin-babel";
// @ts-expect-error type error without @types/node package
import process from "node:process";
// @ts-expect-error type error without @types/node package
import { execSync } from "node:child_process";
const host = process.env.TAURI_DEV_HOST;

/**
 * The year of the commit built, the last of the copyright's years in About ZShell: a version
 * built again later still says when it was made. This year without git (a source archive),
 * with a warning: a git that fails (a checkout it calls of dubious ownership, say) would
 * otherwise go unnoticed.
 */
function commitYear(): number {
  let year = NaN;
  let error: unknown;
  try {
    year = Number(execSync("git log -1 --format=%cd --date=format:%Y", { encoding: "utf8", stdio: ["ignore", "pipe", "pipe"] }).trim());
  } catch (e) {
    error = e;
  }
  if (Number.isInteger(year) && year > 0) return year;
  const now = new Date().getFullYear();
  const reason = error instanceof Error ? `: ${error.message.trim()}` : ".";
  console.warn(`Could not get the commit's year from git, so the copyright runs to ${now}${reason}`);
  return now;
}

// https://vite.dev/config/
export default defineConfig(() => ({
  // React Compiler memoizes the components and hooks; every one of them must compile
  // (src/compiler.test.ts checks, and "渲染与 memo" in docs/ARCHITECTURE.md says why).
  plugins: [react(), babel({ presets: [reactCompilerPreset()] })],
  define: { __COMMIT_YEAR__: JSON.stringify(commitYear()) },

  test: {
    // Vitest caches a test file's transform while the file is unchanged, `import.meta.glob`
    // included: the tests that list the sources that way (layers, icons, React Compiler…)
    // would miss a new file until then. Turning the cache off costs well under a second.
    fsModuleCache: false,
    // Stylesheets are read as text by styles.test.ts, which Vitest leaves empty by default (the
    // pattern has no `$`: the id ends in `?raw`).
    css: { include: [/\.css/] },
  },

  // Vite options tailored for Tauri development and only applied in `tauri dev` or `tauri build`
  //
  // 1. prevent Vite from obscuring rust errors
  clearScreen: false,
  // xterm.js alone is ~500 kB, and React Compiler's memoization adds ~150 kB; bundle size
  // matters little for a locally loaded desktop app.
  build: {
    chunkSizeWarningLimit: 2000,
    // React Compiler runs through Babel and takes most of the build's time on every build:
    // known, so not reported each time.
    rolldownOptions: { checks: { bundlerTimings: false } },
  },

  // 2. tauri expects a fixed port, fail if that port is not available. Ports below ~15000 can fall in the ranges
  //    Windows reserves for Hyper-V / WinNAT when the dynamic port range starts low (listen fails with EACCES), and
  //    49152 and above is the default dynamic range, so the ports sit between the two.
  server: {
    port: 31420,
    strictPort: true,
    host: host || false,
    hmr: host
      ? {
          protocol: "ws",
          host,
          port: 31421,
        }
      : undefined,
    watch: {
      // 3. tell Vite to ignore watching `src-tauri`
      ignored: ["**/src-tauri/**"],
    },
  },
}));
