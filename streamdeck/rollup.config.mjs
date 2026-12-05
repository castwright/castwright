// SPDX-License-Identifier: AGPL-3.0-or-later
import commonjs from "@rollup/plugin-commonjs";
import nodeResolve from "@rollup/plugin-node-resolve";
import typescript from "@rollup/plugin-typescript";

const sdPlugin = "com.castwright.streamdeck.sdPlugin";

/** @type {import("rollup").RollupOptions} */
export default {
  input: "src/plugin.ts",
  output: {
    file: `${sdPlugin}/bin/plugin.js`,
    format: "esm",
    sourcemap: true,
    sourcemapPathTransform: (p, map) => new URL(p, `file://${map}`).href,
  },
  plugins: [
    typescript({ tsconfig: "./tsconfig.json", include: ["src/**/*.ts"], outDir: `${sdPlugin}/bin`, noEmitOnError: true }),
    nodeResolve({ browser: false, exportConditions: ["node"], preferBuiltins: true }),
    commonjs(),
    {
      name: "emit-module-package-file",
      generateBundle() {
        this.emitFile({ fileName: "package.json", source: `{ "type": "module" }`, type: "asset" });
      },
    },
  ],
  // ws's optional native helpers aren't needed.
  external: ["bufferutil", "utf-8-validate"],
};
