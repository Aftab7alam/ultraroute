import test from "node:test";
import assert from "node:assert/strict";
import fs from "node:fs";
import path from "node:path";
import { createRequire, register } from "node:module";
import { fileURLToPath, pathToFileURL } from "node:url";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const frontendDir = path.resolve(__dirname, "..");
const frontendSrcDir = path.join(frontendDir, "src");
const requireFromFrontend = createRequire(path.join(frontendDir, "package.json"));

const aliasLoaderSource = `
import fs from "node:fs";
import path from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

const SRC_ROOT = ${JSON.stringify(frontendSrcDir)};

function resolveWithExtension(candidate) {
  if (fs.existsSync(candidate) && fs.statSync(candidate).isFile()) return candidate;
  for (const ext of [".js", ".jsx", ".mjs", ".json"]) {
    const withExt = candidate + ext;
    if (fs.existsSync(withExt) && fs.statSync(withExt).isFile()) return withExt;
  }
  if (fs.existsSync(candidate) && fs.statSync(candidate).isDirectory()) {
    for (const indexFile of ["index.js", "index.jsx", "index.mjs"]) {
      const idx = path.join(candidate, indexFile);
      if (fs.existsSync(idx) && fs.statSync(idx).isFile()) return idx;
    }
  }
  return null;
}

export async function resolve(specifier, context, nextResolve) {
  if (specifier.startsWith("@/")) {
    const target = resolveWithExtension(path.join(SRC_ROOT, specifier.slice(2)));
    if (target) return { url: pathToFileURL(target).href, shortCircuit: true };
  }
  if ((specifier.startsWith("./") || specifier.startsWith("../")) && context.parentURL?.startsWith("file:")) {
    const parentDir = path.dirname(fileURLToPath(context.parentURL));
    if (parentDir.startsWith(SRC_ROOT)) {
      const target = resolveWithExtension(path.resolve(parentDir, specifier));
      if (target) return { url: pathToFileURL(target).href, shortCircuit: true };
    }
  }
  return nextResolve(specifier, context);
}
`;

register(`data:text/javascript,${encodeURIComponent(aliasLoaderSource)}`, pathToFileURL(fileURLToPath(import.meta.url)));

test("ModelSelectModal imports cachedJson cleanly and renders combo picker without runtime ReferenceError", async () => {
  const modalPath = path.join(frontendSrcDir, "shared/components/ModelSelectModal.jsx");
  const modalSrc = fs.readFileSync(modalPath, "utf8");
  assert.match(modalSrc, /import\s*\{[^}]*\bcachedJson\b[^}]*\}\s*from\s*["']@\/shared\/utils\/cachedJson["']/);

  // Transform JSX with esbuild and render server-side to catch undefined runtime refs inside component render paths.
  const viteDir = path.dirname(requireFromFrontend.resolve("vite/package.json"));
  const esbuildPath = requireFromFrontend.resolve("esbuild", {
    paths: [viteDir, frontendDir, path.resolve(frontendDir, "..")],
  });
  const esbuild = await import(pathToFileURL(esbuildPath).href);
  const reactPath = requireFromFrontend.resolve("react");
  const reactJsxRuntimePath = requireFromFrontend.resolve("react/jsx-runtime");
  const reactDomServerPath = requireFromFrontend.resolve("react-dom/server");
  const propTypesPath = requireFromFrontend.resolve("prop-types");
  const React = await import(pathToFileURL(reactPath).href);
  const { renderToStaticMarkup } = await import(pathToFileURL(reactDomServerPath).href);

  const built = await esbuild.build({
    entryPoints: [modalPath],
    bundle: true,
    write: false,
    format: "esm",
    platform: "node",
    mainFields: ["module", "main"],
    external: ["react", "react-dom", "react-dom/server", "react/jsx-runtime", "prop-types"],
    plugins: [
      {
        name: "resolve-frontend-external-urls",
        setup(build) {
          build.onResolve({ filter: /^@?\// }, (args) => {
            if (args.path.startsWith("@/")) {
              const base = path.join(frontendSrcDir, args.path.slice(2));
              for (const ext of ["", ".js", ".jsx", ".mjs", ".json"]) {
                const candidate = base + ext;
                if (fs.existsSync(candidate) && fs.statSync(candidate).isFile()) {
                  return { path: candidate };
                }
              }
            }
            return undefined;
          });
        },
      },
    ],
    loader: { ".js": "jsx", ".jsx": "jsx" },
  });

  const code = built.outputFiles[0].text
    .replaceAll('"react/jsx-runtime"', JSON.stringify(pathToFileURL(reactJsxRuntimePath).href))
    .replaceAll("'react/jsx-runtime'", JSON.stringify(pathToFileURL(reactJsxRuntimePath).href))
    .replaceAll('"react"', JSON.stringify(pathToFileURL(reactPath).href))
    .replaceAll("'react'", JSON.stringify(pathToFileURL(reactPath).href))
    .replaceAll('"prop-types"', JSON.stringify(pathToFileURL(propTypesPath).href))
    .replaceAll("'prop-types'", JSON.stringify(pathToFileURL(propTypesPath).href));
  const mod = await import(`data:text/javascript;base64,${Buffer.from(code).toString("base64")}`);
  const ModelSelectModal = mod.default;

  const html = renderToStaticMarkup(
    React.createElement(ModelSelectModal, {
      isOpen: true,
      onClose: () => {},
      onSelect: () => {},
      comboPicker: true,
      currentComboName: "my-combo",
      activeProviders: [
        { provider: "openai", name: "OpenAI Main", authType: "apikey", isActive: true },
      ],
      title: "Add Model to Combo",
    }),
  );

  assert.match(html, /Add Model to Combo/);
  assert.match(html, /Loading models/i);
});

test("playgroundWorking normalizes canonical objects, legacy strings, slash IDs, custom nodes, and filters disabled/blocked", async () => {
  const {
    ALL_PROVIDERS_ID,
    normalizeWorkingModelsList,
    derivePlaygroundCatalogState,
  } = await import("../src/shared/utils/playgroundWorking.js");

  const nodes = [
    { id: "openai-compatible-node-1", name: "Custom OR", prefix: "orx", type: "openai-compatible" },
  ];
  const providers = [
    { id: "openai", name: "OpenAI", models: [{ id: "gpt-4o", name: "GPT-4o", request: "openai/gpt-4o", test: "ok" }] },
    { id: "openai-compatible-node-1", name: "Custom OR", models: [{ id: "meta-llama/llama-3", name: "Llama 3", request: "orx/meta-llama/llama-3", test: "untested" }] },
  ];

  const normalized = normalizeWorkingModelsList(
    [
      {
        provider: "openai",
        alias: "openai",
        id: "gpt-4o",
        fullModel: "openai/gpt-4o",
        name: "GPT-4o",
        testedAt: "2027-01-01T00:00:00Z",
        kind: "chat",
      },
      {
        provider: "openai-compatible-node-1",
        alias: "orx",
        id: "meta-llama/llama-3",
        fullModel: "orx/meta-llama/llama-3",
        name: "Llama 3",
        kind: "chat",
      },
      {
        provider: "openai",
        alias: "openai",
        id: "disabled-one",
        fullModel: "openai/disabled-one",
        name: "Disabled",
        kind: "chat",
      },
      "openai/blocked-one",
      "openai/legacy-ok",
    ],
    {
      providers,
      nodes,
      hiddenMap: { openai: ["disabled-one"] },
      blocksMap: { openai: ["blocked-one"] },
    },
  );

  assert.equal(normalized.length, 3);
  assert.ok(normalized.some((m) => m.fullModel === "openai/gpt-4o" && m.provider === "openai"));
  assert.ok(normalized.some((m) => m.fullModel === "orx/meta-llama/llama-3" && m.provider === "openai-compatible-node-1"));
  assert.ok(normalized.some((m) => m.fullModel === "openai/legacy-ok" && m.provider === "openai"));
  assert.ok(!normalized.some((m) => m.id === "disabled-one"));
  assert.ok(!normalized.some((m) => m.id === "blocked-one"));

  const stateAll = derivePlaygroundCatalogState({
    workingOnly: true,
    workingList: normalized,
    eligibleProviders: providers,
    providerId: ALL_PROVIDERS_ID,
    nodeNames: { "openai-compatible-node-1": "Custom OR" },
  });
  assert.equal(stateAll.providerOptions.length, 2);
  assert.equal(stateAll.modelOptions.length, 3);
  assert.ok(stateAll.modelOptions.some((o) => o.value === "orx/meta-llama/llama-3"));

  const stateSingle = derivePlaygroundCatalogState({
    workingOnly: true,
    workingList: normalized,
    eligibleProviders: providers,
    providerId: "openai-compatible-node-1",
    nodeNames: { "openai-compatible-node-1": "Custom OR" },
  });
  assert.equal(stateSingle.modelOptions.length, 1);
  assert.equal(stateSingle.modelOptions[0].value, "orx/meta-llama/llama-3");

  const emptyState = derivePlaygroundCatalogState({
    workingOnly: true,
    workingList: [],
    eligibleProviders: providers,
    providerId: ALL_PROVIDERS_ID,
  });
  assert.equal(emptyState.providerOptions.length, 0);
  assert.equal(emptyState.modelOptions.length, 0);
});

test("sidebarState clamps widths, steps cleanly, and persists to localStorage safely", async () => {
  const {
    SIDEBAR_MIN_WIDTH,
    SIDEBAR_MAX_WIDTH,
    SIDEBAR_DEFAULT_WIDTH,
    clampSidebarWidth,
    stepSidebarWidth,
    readSidebarPreferences,
    writeSidebarPreferences,
  } = await import("../src/shared/utils/sidebarState.js");

  assert.equal(clampSidebarWidth(120), SIDEBAR_MIN_WIDTH);
  assert.equal(clampSidebarWidth(500), SIDEBAR_MAX_WIDTH);
  assert.equal(clampSidebarWidth("not-a-number"), SIDEBAR_DEFAULT_WIDTH);
  assert.equal(clampSidebarWidth(244.6), 245);
  assert.equal(stepSidebarWidth(288, -16), 272);
  assert.equal(stepSidebarWidth(200, -50), SIDEBAR_MIN_WIDTH);

  const store = new Map();
  const mockStorage = {
    getItem: (k) => (store.has(k) ? store.get(k) : null),
    setItem: (k, v) => { store.set(k, String(v)); },
  };
  writeSidebarPreferences(mockStorage, { collapsed: true, width: 320 });
  assert.deepEqual(readSidebarPreferences(mockStorage), { collapsed: true, width: 320 });

  writeSidebarPreferences(mockStorage, { collapsed: false, width: 999 });
  assert.deepEqual(readSidebarPreferences(mockStorage), { collapsed: false, width: SIDEBAR_MAX_WIDTH });

  const brokenStorage = {
    getItem: () => { throw new Error("SecurityError"); },
    setItem: () => { throw new Error("QuotaExceededError"); },
  };
  assert.doesNotThrow(() => writeSidebarPreferences(brokenStorage, { collapsed: true, width: 250 }));
  assert.deepEqual(readSidebarPreferences(brokenStorage), { collapsed: false, width: SIDEBAR_DEFAULT_WIDTH });
});

test("Models page uses single-scroll windowing with comma metadata query and ModelBatchTest emits activeModels", () => {
  const modelsPageSrc = fs.readFileSync(path.join(frontendSrcDir, "pages/models/page.jsx"), "utf8");
  assert.ok(!/\bPAGE_SIZE\b/.test(modelsPageSrc), "Legacy pagination PAGE_SIZE must be removed");
  assert.match(modelsPageSrc, /IntersectionObserver/);
  assert.match(modelsPageSrc, /Show more/);
  assert.match(modelsPageSrc, /\/api\/models\/metadata\?ids=\$\{encodeURIComponent\(chunk\.join\(","\)\)\}/);
  assert.doesNotMatch(modelsPageSrc, /\.join\("\|"\)/);

  const batchSrc = fs.readFileSync(path.join(frontendSrcDir, "pages/providers/components/ModelBatchTest.jsx"), "utf8");
  assert.match(batchSrc, /onActiveModelsChange/);
  assert.match(batchSrc, /snapshot\.activeModels/);
});
