import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { access, readdir, readFile } from "node:fs/promises";
import { describe, it } from "node:test";

const ROOT_URL = new URL("../../", import.meta.url);
const WORKFLOWS_URL = new URL(".github/workflows/", ROOT_URL);
const BENCH_WORKFLOW_URL = new URL("bench.yml", WORKFLOWS_URL);
const CI_WORKFLOW_URL = new URL("ci.yml", WORKFLOWS_URL);
const COVERAGE_WORKFLOW_URL = new URL("coverage.yml", WORKFLOWS_URL);
const RELEASE_WORKFLOW_URL = new URL("release.yml", WORKFLOWS_URL);
const CONTRIBUTING_URL = new URL("CONTRIBUTING.md", ROOT_URL);
const DEPENDABOT_CONFIG_URL = new URL(".github/dependabot.yml", ROOT_URL);
const FALLOW_CONFIG_URL = new URL(".fallowrc.json", ROOT_URL);
const PACKAGE_JSON_URL = new URL("package.json", ROOT_URL);
const README_URL = new URL("README.md", ROOT_URL);
const SETUP_RUST_ACTION_URL = new URL(".github/actions/setup-rust/action.yml", ROOT_URL);
const RUST_TOOLCHAIN_URL = new URL("rust-toolchain.toml", ROOT_URL);
const RUST_TOOLCHAIN_ACTION = "dtolnay/rust-toolchain@4be7066ada62dd38de10e7b70166bc74ed198c30";
/** The pinned installer is read from the workflows rather than duplicated here:
 * a version bump re-pins every `uses:` at once, and asserting one literal SHA
 * only turns that bump into a test failure. What the policy actually protects
 * is that the action stays SHA-pinned, declares its tool version, and reads the
 * same in every workflow. */
const WASM_PACK_INSTALL =
  / {6}- name: Install wasm-pack\n(?<condition>(?: {8}if: .*\n)?) {8}uses: (?<action>taiki-e\/install-action@[0-9a-f]{40} # v\d+\.\d+\.\d+)\n {8}with:\n {10}tool: (?<tool>wasm-pack@\d+\.\d+\.\d+)\n/u;
const WASM_PACK_WORKFLOWS = new Map([
  ["bench.yml", "        if: matrix.kind == 'node'\n"],
  ["ci.yml", ""],
  ["coverage.yml", ""],
  ["release.yml", ""],
]);

const trackedPackageLocks = async () => {
  const tracked = execFileSync("git", ["ls-files", "--", ":(glob)**/package-lock.json"], {
    cwd: ROOT_URL,
    encoding: "utf8",
  })
    .trim()
    .split("\n")
    .filter(Boolean);

  const existing = await Promise.all(
    tracked.map(async (path) => {
      try {
        await access(new URL(path, ROOT_URL));
        return path;
      } catch {
        return null;
      }
    }),
  );

  return existing.filter((path) => path !== null);
};

const workflowFiles = async () => {
  const entries = await readdir(WORKFLOWS_URL, { withFileTypes: true });
  return entries.filter((entry) => entry.isFile() && /\.ya?ml$/.test(entry.name));
};

const workflowSteps = (workflow, action) => {
  const matches = [...workflow.matchAll(new RegExp(`^(\\s*)- uses: ${action}[^\\n]*$`, "gm"))];

  return matches.map((match) => {
    const start = match.index;
    const remaining = workflow.slice(start + match[0].length + 1);
    const nextStep = remaining.search(new RegExp(`^${match[1]}- `, "m"));
    return nextStep === -1
      ? workflow.slice(start)
      : workflow.slice(start, start + match[0].length + 1 + nextStep);
  });
};

const workflowJob = (workflow, jobName) => {
  const marker = `  ${jobName}:\n`;
  const start = workflow.indexOf(marker);
  assert.notEqual(start, -1, `missing ${jobName} job`);

  const bodyStart = start + marker.length;
  const remaining = workflow.slice(bodyStart);
  const nextJob = remaining.search(/^  [\w-]+:/m);
  return nextJob === -1 ? remaining : remaining.slice(0, nextJob);
};

const assertSafeNapiConsumer = (name, contents) => {
  const unsafeBuilds = [
    /\bnapi build\b/,
    /\bpnpm\b[^\n]*--filter @srcmap\/(?:codec|sourcemap)(?=\s)[^\n]*\bbuild\b/,
    /\b(?:cd|working-directory:)\s+packages\/(?:codec|sourcemap)(?=\s|$)/m,
    /\bpnpm\b[^\n]*--dir\s+packages\/(?:codec|sourcemap)(?=\s)[^\n]*\bbuild\b/,
  ];

  for (const unsafeBuild of unsafeBuilds) {
    assert.doesNotMatch(contents, unsafeBuild, `${name}: use the no-js bootstrap`);
  }
};

describe("JavaScript dependency policy", () => {
  it("keeps pnpm-lock.yaml as the only tracked JavaScript lockfile", async () => {
    assert.deepEqual(await trackedPackageLocks(), []);
  });

  it("uses frozen pnpm installs in every workflow", async () => {
    for (const entry of await workflowFiles()) {
      const workflow = await readFile(new URL(entry.name, WORKFLOWS_URL), "utf8");
      assert.doesNotMatch(workflow, /--no-frozen-lockfile/, entry.name);

      const installs = workflow.split("\n").filter((line) => /\bpnpm install\b/.test(line));

      for (const install of installs) {
        assert.match(install, /--ignore-scripts\b/, `${entry.name}: ${install.trim()}`);
        assert.match(install, /--frozen-lockfile\b/, `${entry.name}: ${install.trim()}`);
      }
    }
  });
});

describe("Generated artifact policy", () => {
  it("ignores generated wasm-pack binaries during artifactless analysis", async () => {
    const config = JSON.parse(await readFile(FALLOW_CONFIG_URL, "utf8"));

    assert.ok(config.ignoreUnresolvedImports.includes("**/srcmap_*_wasm_bg.wasm"));
  });

  it("uses one safe bootstrap command for JavaScript test artifacts", async () => {
    const packageJson = JSON.parse(await readFile(PACKAGE_JSON_URL, "utf8"));
    assert.equal(
      packageJson.scripts["build:test-artifacts"],
      "pnpm run build:test-artifacts:napi && pnpm run build:test-artifacts:wasm",
    );
    assert.equal(
      packageJson.scripts["build:test-artifacts:napi"],
      "pnpm --filter @srcmap/codec exec napi build --release --platform --no-js --dts ../../target/napi-codec.d.ts && pnpm --filter @srcmap/sourcemap exec napi build --release --platform --no-js --dts ../../target/napi-sourcemap.d.ts",
    );
    assert.equal(
      packageJson.scripts["build:test-artifacts:wasm"],
      "pnpm --filter @srcmap/sourcemap-wasm build:all && pnpm --filter @srcmap/generator-wasm build:all && pnpm --filter @srcmap/remapping-wasm build:all && pnpm --filter @srcmap/symbolicate-wasm build:all && pnpm --filter @srcmap/scopes-wasm build",
    );

    const workflow = await readFile(CI_WORKFLOW_URL, "utf8");
    const job = workflowJob(workflow, "js-runtime");
    assert.match(
      job,
      /      - name: Build JavaScript test artifacts\n        run: corepack pnpm run build:test-artifacts/,
    );
    assert.doesNotMatch(job, /corepack pnpm --filter @srcmap\/.+ build/);
  });

  it("keeps every non-release NAPI consumer on the no-js bootstrap", async () => {
    const ci = await readFile(CI_WORKFLOW_URL, "utf8");
    const coverage = await readFile(COVERAGE_WORKFLOW_URL, "utf8");
    const bench = await readFile(BENCH_WORKFLOW_URL, "utf8");
    const contributing = await readFile(CONTRIBUTING_URL, "utf8");
    const readme = await readFile(README_URL, "utf8");
    assert.match(workflowJob(coverage, "coverage"), /corepack pnpm run build:test-artifacts:napi/);
    assert.match(bench, /corepack pnpm run build:test-artifacts:napi/);
    assert.match(contributing, /corepack pnpm run build:test-artifacts:napi/);
    assert.match(readme, /corepack pnpm run build:test-artifacts:napi/);

    for (const [name, contents] of [
      ["ci.yml", ci],
      ["coverage.yml", coverage],
      ["bench.yml", bench],
      ["CONTRIBUTING.md", contributing],
      ["README.md", readme],
    ]) {
      assertSafeNapiConsumer(name, contents);
    }
  });

  it("rejects direct and package-local NAPI build variants", () => {
    for (const unsafeBuild of [
      "corepack pnpm exec napi build --release",
      "run: corepack pnpm run build\nworking-directory: packages/codec",
      "corepack pnpm --dir packages/sourcemap run build",
    ]) {
      assert.throws(() => assertSafeNapiConsumer("fixture", unsafeBuild));
    }
  });
});

describe("Dependabot policy", () => {
  it("holds only memchr 2.8.3 after its failed performance gate", async () => {
    const config = await readFile(DEPENDABOT_CONFIG_URL, "utf8");

    assert.match(
      config,
      /# memchr 2\.8\.3 regressed the performance gate; retry with the next release\.\n\s+- dependency-name: memchr\n\s+versions: \["2\.8\.3"\]/,
    );
  });

  it("takes the build toolchain from rust-toolchain.toml", async () => {
    const toolchain = await readFile(RUST_TOOLCHAIN_URL, "utf8");
    assert.match(toolchain, /^channel = "\d+\.\d+\.\d+"$/m);

    for (const entry of await workflowFiles()) {
      const workflow = await readFile(new URL(entry.name, WORKFLOWS_URL), "utf8");
      const direct = workflow
        .split("\n")
        .filter((line) => line.includes("dtolnay/rust-toolchain@"));
      for (const use of direct) {
        const start = workflow.indexOf(use);
        const step = workflow.slice(start, start + 200);
        assert.match(
          step,
          /steps\.msrv\.outputs\.version/,
          `${entry.name}: use $/.github/actions/setup-rust`,
        );
      }
    }
  });

  it("pins the manually managed stable Rust toolchain consistently", async () => {
    let consumers = 0;

    for (const entry of await workflowFiles()) {
      const workflow = await readFile(new URL(entry.name, WORKFLOWS_URL), "utf8");
      const uses = workflow.split("\n").filter((line) => line.includes("dtolnay/rust-toolchain@"));
      consumers += uses.length;

      for (const use of uses) {
        assert.ok(use.includes(RUST_TOOLCHAIN_ACTION), `${entry.name}: ${use.trim()}`);
      }
    }

    const action = await readFile(SETUP_RUST_ACTION_URL, "utf8");
    const actionUses = action
      .split("\n")
      .filter((line) => line.includes("dtolnay/rust-toolchain@"));
    consumers += actionUses.length;
    for (const use of actionUses) {
      assert.ok(use.includes(RUST_TOOLCHAIN_ACTION), `setup-rust: ${use.trim()}`);
    }

    assert.ok(consumers > 0, "expected at least one Rust toolchain consumer");

    const config = await readFile(DEPENDABOT_CONFIG_URL, "utf8");
    const githubActionsStart = config.indexOf("  - package-ecosystem: github-actions\n");
    assert.notEqual(githubActionsStart, -1, "missing GitHub Actions ecosystem");
    const githubActions = config.slice(githubActionsStart);
    assert.match(
      githubActions,
      /# The stable branch has no current versioned release; synchronize its commit pin manually\.\n\s+- dependency-name: dtolnay\/rust-toolchain/,
    );
  });
});

describe("Checkout credential policy", () => {
  it("does not persist GitHub credentials in workflow worktrees", async () => {
    for (const entry of await workflowFiles()) {
      const workflow = await readFile(new URL(entry.name, WORKFLOWS_URL), "utf8");

      for (const step of workflowSteps(workflow, "actions/checkout@")) {
        assert.match(
          step,
          /^\s+persist-credentials: false$/m,
          `${entry.name}: checkout must disable persisted credentials`,
        );
      }
    }
  });

  it("uses a step-scoped token and explicit authenticated remote for badge pushes", async () => {
    const workflow = await readFile(COVERAGE_WORKFLOW_URL, "utf8");
    const job = workflowJob(workflow, "coverage");
    const badgeStep = job.slice(job.indexOf("      - name: Update coverage badges"));

    assert.match(badgeStep, /^        env:\n          GH_TOKEN: \$\{\{ github\.token \}\}$/m);
    assert.doesNotMatch(job, /^    env:\n(?:      .*\n)*      GH_TOKEN:/m);
    assert.doesNotMatch(badgeStep, /git push origin badges/);
    const authenticatedPushes = badgeStep.match(
      /git push "https:\/\/x-access-token:\$\{GH_TOKEN\}@github\.com\/\$\{GITHUB_REPOSITORY\}\.git" badges/g,
    );
    assert.equal(authenticatedPushes?.length, 2);
  });
});

describe("Pinned installer policy", () => {
  it("specifies a tool for every install-action step", async () => {
    for (const entry of await workflowFiles()) {
      const workflow = await readFile(new URL(entry.name, WORKFLOWS_URL), "utf8");

      for (const step of workflowSteps(workflow, "taiki-e/install-action@")) {
        assert.match(step, /^\s+tool: \S+$/m, `${entry.name}: install-action must specify a tool`);
      }
    }
  });
});

describe("Pinned wasm-pack installation policy", () => {
  it("uses only the pinned install action for wasm-pack in every workflow", async () => {
    const pins = new Map();

    for (const entry of await workflowFiles()) {
      const workflow = await readFile(new URL(entry.name, WORKFLOWS_URL), "utf8");

      assert.doesNotMatch(workflow, /rustwasm\.github\.io\/wasm-pack/, entry.name);
      assert.doesNotMatch(workflow, /curl[^\n|]*\|\s*sh/, entry.name);

      const condition = WASM_PACK_WORKFLOWS.get(entry.name);
      if (condition !== undefined) {
        const install = WASM_PACK_INSTALL.exec(workflow);
        assert.ok(install, `${entry.name}: missing pinned wasm-pack installer`);
        assert.equal(
          install.groups.condition,
          condition,
          `${entry.name}: unexpected condition on the wasm-pack install step`,
        );
        pins.set(entry.name, `${install.groups.action} ${install.groups.tool}`);
      }

      if (/\bwasm-pack (?:build|test)\b/.test(workflow)) {
        assert.ok(
          WASM_PACK_WORKFLOWS.has(entry.name),
          `${entry.name}: wasm-pack use is missing from the pinned installer policy`,
        );
      }
    }

    assert.deepEqual(
      [...WASM_PACK_WORKFLOWS.keys()].filter((name) => !pins.has(name)),
      [],
      "every workflow covered by the policy must declare the installer",
    );
    assert.equal(
      new Set(pins.values()).size,
      1,
      `workflows disagree on the wasm-pack pin: ${[...pins]
        .map(([name, pin]) => `${name} uses ${pin}`)
        .join(", ")}`,
    );
  });
});

describe("Benchmark runner compatibility", () => {
  it("keeps CodSpeed simulation on a supported host without downgrading matrix generation", async () => {
    const workflow = await readFile(BENCH_WORKFLOW_URL, "utf8");
    const benchmark = workflowJob(workflow, "benchmark");
    const assertSupportedHost = (job) => {
      assert.match(
        job,
        /^    runs-on: ubuntu-24\.04$/m,
        "CodSpeed simulation requires Ubuntu 24.04",
      );
    };

    assert.match(benchmark, /^          mode: \$\{\{ matrix\.mode \}\}$/m);
    assertSupportedHost(benchmark);
    assert.throws(() => assertSupportedHost(benchmark.replace("ubuntu-24.04", "ubuntu-26.04")));
    assert.match(workflowJob(workflow, "benchmark-matrix"), /^    runs-on: ubuntu-26\.04$/m);
  });

  it("measures the rayon benchmarks only with walltime on the macro runner", async () => {
    const matrix = execFileSync("node", [".github/scripts/generate-benchmark-matrix.mjs"], {
      cwd: ROOT_URL,
      encoding: "utf8",
      env: { ...process.env, GITHUB_EVENT_NAME: "workflow_dispatch", GITHUB_OUTPUT: "" },
    });
    const benches = JSON.parse(matrix).map((shard) => shard.bench);
    assert.ok(!benches.includes("vlq_parallel"), "simulation must not run vlq_parallel");
    assert.ok(!benches.includes("generate_parallel"), "simulation must not run generate_parallel");

    const workflow = await readFile(BENCH_WORKFLOW_URL, "utf8");
    const job = workflowJob(workflow, "parallel");
    assert.match(job, /^    runs-on: codspeed-macro-arm64-graviton-ubuntu-22-04$/m);
    // Macro runner minutes are limited, so the job runs only at night and on
    // demand.
    assert.match(
      job,
      /^    if: github\.event_name == 'schedule' \|\| github\.event_name == 'workflow_dispatch'$/m,
    );
    assert.match(
      workflowJob(workflow, "benchmark-matrix"),
      /^    if: github\.event_name != 'schedule'$/m,
    );
    // A newer push must not cancel the nightly run while it waits in the
    // group of main.
    assert.match(
      workflow,
      /^ {2}group: bench-\$\{\{ github\.event_name == 'schedule' && github\.run_id \|\| github\.ref \}\}$/m,
    );
    assert.match(job, /^          mode: walltime$/m);
    assert.match(job, /--bench vlq_parallel/);
    assert.match(job, /--bench generate_parallel/);
    assert.doesNotMatch(
      job,
      /RUSTFLAGS:.*--cfg codspeed/,
      "--cfg codspeed selects the simulation harness, so walltime gets no results",
    );
    for (const bench of [
      "crates/codec/benches/vlq_parallel.rs",
      "crates/generator/benches/generate_parallel.rs",
    ]) {
      const source = await readFile(new URL(bench, ROOT_URL), "utf8");
      assert.match(
        source,
        /^use codspeed_criterion_compat::/m,
        `${bench} needs the walltime-capable harness`,
      );
    }
  });
});

describe("CodSpeed upload source", () => {
  it("uploads to CodSpeed only from bench.yml", async () => {
    // CodSpeed takes the results for one commit from one run of one workflow.
    // A second workflow on the same commit gets "Benchmarks ran in several CI
    // workflows".
    const uploaders = [];
    for (const file of (await readdir(WORKFLOWS_URL)).filter((name) => name.endsWith(".yml"))) {
      const source = await readFile(new URL(file, WORKFLOWS_URL), "utf8");
      if (/uses: CodSpeedHQ\/action@/.test(source)) uploaders.push(file);
    }
    assert.deepEqual(uploaders, ["bench.yml"]);
  });
});

describe("Rust feature coverage", () => {
  it("keeps platform tests bounded and compiles every target", async () => {
    const workflow = await readFile(CI_WORKFLOW_URL, "utf8");
    const job = workflowJob(workflow, "check");

    assert.match(job, /cargo test --workspace --lib --bins --tests --examples/);
    assert.match(job, /cargo check --workspace --all-targets/);
    assert.doesNotMatch(job, /cargo test --workspace --all-targets/);
  });

  it("tests both parallel encoders in Linux CI", async () => {
    const workflow = await readFile(CI_WORKFLOW_URL, "utf8");
    const job = workflowJob(workflow, "parallel-features");

    assert.match(job, /^    runs-on: ubuntu-26.04$/m);
    assert.match(job, /^        run: cargo test -p srcmap-codec --features parallel$/m);
    assert.match(job, /^        run: cargo test -p srcmap-generator --features parallel$/m);
  });

  it("checks Cargo advisories across all features", async () => {
    const workflow = await readFile(CI_WORKFLOW_URL, "utf8");
    const job = workflowJob(workflow, "deny");
    const action = [
      "      - uses: EmbarkStudios/cargo-deny-action@3c6349835b2b7b196a839186cb8b78e02f7b5f25 # v2",
      "        with:",
      "          arguments: --all-features",
    ].join("\n");

    assert.ok(job.includes(action), "Cargo Deny must check the all-features graph");
  });
});

describe("Release supply-chain policy", () => {
  it("keeps dependency execution outside the approval-gated publisher", async () => {
    const workflow = await readFile(RELEASE_WORKFLOW_URL, "utf8");
    const assertPublisher = (job) => {
      assert.match(job, /^    environment: release$/m);
      assert.doesNotMatch(job, /actions\/checkout@|pnpm exec|pnpm install|npm ci/);
      assert.match(job, /sha256sum --check --strict SHA256SUMS/);
      for (const line of job.split("\n").filter((line) => /\bnpm publish\b/.test(line))) {
        assert.match(line, /--ignore-scripts/);
      }
    };
    const publisher = workflowJob(workflow, "publish-npm");
    assertPublisher(publisher);
    assert.throws(() => assertPublisher(publisher.replace("--ignore-scripts", "")));
    assert.throws(() => assertPublisher(publisher + "\n        run: pnpm exec napi artifacts"));
    assert.doesNotMatch(workflowJob(workflow, "prepare-npm"), /id-token: write|contents: write/);
  });

  it("lets a started release run finish its publish jobs", async () => {
    const workflow = await readFile(RELEASE_WORKFLOW_URL, "utf8");

    assert.match(
      workflow,
      /^concurrency:\n {2}group: release-\$\{\{ github\.ref \}\}\n {2}cancel-in-progress: false$/m,
    );
  });

  it("contains no ad hoc npm installs", async () => {
    const workflow = await readFile(RELEASE_WORKFLOW_URL, "utf8");

    assert.doesNotMatch(workflow, /\bnpm install\b/);
  });

  it("requires provenance for every npm publish attempt", async () => {
    const workflow = await readFile(RELEASE_WORKFLOW_URL, "utf8");
    const publishes = workflow.split("\n").filter((line) => /\bnpm publish\b/.test(line));

    assert.ok(publishes.length > 0, "release workflow must publish npm packages");
    for (const publish of publishes) {
      assert.match(publish, /--provenance\b/, publish.trim());
    }
    assert.doesNotMatch(workflow, /retrying without provenance/i);
  });

  it("uses ordered frozen tooling for both NAPI package builds", async () => {
    const workflow = await readFile(RELEASE_WORKFLOW_URL, "utf8");
    const buildJob = workflowJob(workflow, "build-napi");
    const enable = "      - name: Enable Corepack\n        run: corepack enable";
    const install = [
      "      - name: Install JS dependencies",
      "        run: corepack pnpm install --ignore-scripts --frozen-lockfile",
    ].join("\n");
    const codecBuild = [
      "      - name: Build codec NAPI binary",
      "        run: |",
      "          cd packages/codec",
      "          corepack pnpm exec napi build --release --platform --target ${{ matrix.settings.target }}",
    ].join("\n");
    const sourcemapBuild = [
      "      - name: Build sourcemap NAPI binary",
      "        run: |",
      "          cd packages/sourcemap",
      "          corepack pnpm exec napi build --release --platform --target ${{ matrix.settings.target }}",
    ].join("\n");

    assert.ok(buildJob.includes(enable), "build-napi must enable Corepack");
    assert.ok(buildJob.includes(install), "build-napi must install the frozen workspace");
    assert.ok(buildJob.includes(codecBuild), "missing codec NAPI build step");
    assert.ok(buildJob.includes(sourcemapBuild), "missing sourcemap NAPI build step");
    assert.ok(buildJob.indexOf(enable) < buildJob.indexOf(install));
    assert.ok(buildJob.indexOf(install) < buildJob.indexOf(codecBuild));
    assert.ok(buildJob.indexOf(install) < buildJob.indexOf(sourcemapBuild));
  });

  it("uses ordered frozen tooling for both NAPI artifact moves", async () => {
    const workflow = await readFile(RELEASE_WORKFLOW_URL, "utf8");
    const publishJob = workflowJob(workflow, "prepare-npm");
    const enable = "      - name: Enable Corepack\n        run: corepack enable";
    const install = [
      "      - name: Install JS dependencies",
      "        run: corepack pnpm install --ignore-scripts --frozen-lockfile",
    ].join("\n");
    const codecArtifacts = [
      "      - name: Move codec artifacts",
      "        run: corepack pnpm exec napi artifacts -d artifacts",
      "        working-directory: packages/codec",
    ].join("\n");
    const sourcemapArtifacts = [
      "      - name: Move sourcemap artifacts",
      "        run: corepack pnpm exec napi artifacts -d artifacts",
      "        working-directory: packages/sourcemap",
    ].join("\n");

    assert.ok(publishJob.includes(enable), "prepare-npm must enable Corepack");
    assert.ok(publishJob.includes(install), "prepare-npm must install the frozen workspace");
    assert.ok(publishJob.includes(codecArtifacts), "missing codec artifact move step");
    assert.ok(publishJob.includes(sourcemapArtifacts), "missing sourcemap artifact move step");
    assert.ok(publishJob.indexOf(enable) < publishJob.indexOf(install));
    assert.ok(publishJob.indexOf(install) < publishJob.indexOf(codecArtifacts));
    assert.ok(publishJob.indexOf(install) < publishJob.indexOf(sourcemapArtifacts));
  });
});

describe("NAPI declaration coverage", () => {
  it("checks generated declarations after the NAPI build and before JavaScript tests", async () => {
    const workflow = await readFile(CI_WORKFLOW_URL, "utf8");
    const job = workflowJob(workflow, "js-runtime");
    const build = "corepack pnpm run build:test-artifacts";
    const declarationStep =
      "      - name: Check N-API declarations\n        run: node .github/scripts/check-napi-declarations.mjs";
    const check = "node .github/scripts/check-napi-declarations.mjs";
    const test = "corepack pnpm run test:js";

    assert.ok(job.includes(declarationStep), "missing explicit NAPI declaration check step");
    assert.ok(job.indexOf(build) < job.indexOf(check), "NAPI declarations must build before check");
    assert.ok(job.indexOf(check) < job.indexOf(test), "NAPI declarations must check before tests");
  });
});

describe("WASM package coverage", () => {
  it("builds symbolicate WASM targets before JavaScript coverage", async () => {
    const workflow = await readFile(COVERAGE_WORKFLOW_URL, "utf8");
    const job = workflowJob(workflow, "coverage");
    const build = "corepack pnpm --filter @srcmap/symbolicate-wasm build:all";
    const coverage = "corepack pnpm run coverage:js";

    assert.ok(job.includes(build), "missing symbolicate WASM coverage build");
    assert.ok(
      job.indexOf(build) < job.indexOf(coverage),
      "symbolicate WASM must build before JS coverage",
    );
  });
});

const stripShellComments = (script) => {
  let out = "";
  let quote = null;
  for (let i = 0; i < script.length; i += 1) {
    const ch = script[i];
    if (quote) {
      out += ch;
      if (ch === "\\" && quote === '"' && i + 1 < script.length) {
        i += 1;
        out += script[i];
      } else if (ch === quote) {
        quote = null;
      }
      continue;
    }
    if (ch === "'" || ch === '"') {
      quote = ch;
      out += ch;
      continue;
    }
    if (ch === "#" && (i === 0 || /\s/.test(script[i - 1]))) {
      while (i < script.length && script[i] !== "\n") i += 1;
      if (i < script.length) out += "\n";
      continue;
    }
    out += ch;
  }
  return out;
};

const splitShellCommands = (script) => {
  const joined = stripShellComments(script).replace(/\\\r?\n/g, " ");
  const commands = [];
  let current = "";
  let quote = null;
  for (let i = 0; i < joined.length; i += 1) {
    const ch = joined[i];
    if (quote) {
      current += ch;
      if (ch === "\\" && quote === '"' && i + 1 < joined.length) {
        i += 1;
        current += joined[i];
      } else if (ch === quote) {
        quote = null;
      }
      continue;
    }
    if (ch === "'" || ch === '"') {
      quote = ch;
      current += ch;
      continue;
    }
    if (ch === "\n" || ch === ";" || ch === "|") {
      if (ch === "|" && joined[i + 1] === "|") i += 1;
      if (current.trim()) commands.push(current.trim());
      current = "";
      continue;
    }
    if (ch === "&" && joined[i + 1] === "&") {
      if (current.trim()) commands.push(current.trim());
      current = "";
      i += 1;
      continue;
    }
    current += ch;
  }
  if (current.trim()) commands.push(current.trim());
  return commands;
};

const extractWorkflowRunScripts = (workflow) => {
  const scripts = [];
  const lines = workflow.split(/\r?\n/);
  for (let i = 0; i < lines.length; i += 1) {
    const match = lines[i].match(/^(\s*(?:-\s+)?)run:\s*(.*)$/);
    if (!match) continue;
    const baseIndent = match[1].length;
    const rest = match[2].trim();
    if (/^[|>][+-]?$/.test(rest)) {
      const block = [];
      let blockIndent = null;
      while (i + 1 < lines.length) {
        const next = lines[i + 1];
        if (!next.trim()) {
          block.push("");
          i += 1;
          continue;
        }
        const indent = next.match(/^\s*/)[0].length;
        if (indent <= baseIndent) break;
        if (blockIndent === null) blockIndent = indent;
        block.push(next.slice(Math.min(blockIndent, indent)));
        i += 1;
      }
      scripts.push(block.join("\n"));
    } else if (rest) {
      scripts.push(rest);
    }
  }
  return scripts;
};

const stripLeadingEnvAssignments = (command) => {
  const tokens = command.trim().split(/\s+/);
  let i = 0;
  while (i < tokens.length && /^[A-Za-z_][A-Za-z0-9_]*=/.test(tokens[i])) i += 1;
  return tokens.slice(i);
};

const parseCargoTestTargets = (workflow) => {
  const targets = [];
  for (const script of extractWorkflowRunScripts(workflow)) {
    for (const command of splitShellCommands(script)) {
      const tokens = stripLeadingEnvAssignments(command);
      if (tokens[0] !== "cargo") continue;
      let subIndex = 1;
      if (tokens[subIndex]?.startsWith("+")) subIndex += 1;
      if (tokens[subIndex] !== "test") continue;

      let pkg = null;
      const integrationTests = [];
      let hasExact = false;
      for (let i = subIndex + 1; i < tokens.length; i += 1) {
        const tok = tokens[i];
        if (tok === "-p" || tok === "--package") {
          pkg = tokens[i + 1] ?? null;
          i += 1;
        } else if (tok.startsWith("--package=")) {
          pkg = tok.slice("--package=".length) || null;
        } else if (tok === "--test") {
          if (tokens[i + 1]) integrationTests.push(tokens[i + 1]);
          i += 1;
        } else if (tok.startsWith("--test=")) {
          const name = tok.slice("--test=".length);
          if (name) integrationTests.push(name);
        } else if (tok === "--exact" || tok.startsWith("--exact=")) {
          hasExact = true;
        }
      }

      for (const name of integrationTests) {
        targets.push({ kind: "integration", pkg, name });
      }
      if (hasExact) {
        targets.push({ kind: "exact", pkg, name: command });
      }
    }
  }
  return targets;
};

const parseNodeTestFilesFromScript = (script) => {
  const files = [];
  for (const command of splitShellCommands(script)) {
    const tokens = stripLeadingEnvAssignments(command);
    if (tokens[0] !== "node") continue;
    let sawTestFlag = false;
    for (let i = 1; i < tokens.length; i += 1) {
      const tok = tokens[i];
      if (tok === "--test") {
        sawTestFlag = true;
        continue;
      }
      if (!sawTestFlag || tok.startsWith("-")) continue;
      if (/\.(?:mjs|cjs|js)$/.test(tok)) files.push(tok);
    }
  }
  return files;
};

const parseWorkflowNodeTestFiles = (workflow) => {
  const files = [];
  for (const script of extractWorkflowRunScripts(workflow)) {
    files.push(...parseNodeTestFilesFromScript(script));
  }
  return files;
};

const workspaceCrateDirs = async () => {
  const map = new Map();
  for (const parent of ["crates", "packages"]) {
    const parentUrl = new URL(`${parent}/`, ROOT_URL);
    for (const entry of await readdir(parentUrl, { withFileTypes: true })) {
      if (!entry.isDirectory()) continue;
      const manifestUrl = new URL(`${entry.name}/Cargo.toml`, parentUrl);
      try {
        const manifest = await readFile(manifestUrl, "utf8");
        const name = manifest.match(/^name\s*=\s*"([^"]+)"/m)?.[1];
        if (name) map.set(name, `${parent}/${entry.name}`);
      } catch {
        // Packages without a Cargo.toml are pure JS wrappers.
      }
    }
  }
  return map;
};

describe("Workflow test targets", () => {
  it("resolves every explicit Rust integration target and forbids unverified --exact filters", async () => {
    const crates = await workspaceCrateDirs();
    let checked = 0;

    for (const entry of await workflowFiles()) {
      const workflow = await readFile(new URL(entry.name, WORKFLOWS_URL), "utf8");
      for (const target of parseCargoTestTargets(workflow)) {
        assert.notEqual(
          target.kind,
          "exact",
          `${entry.name}: unverified --exact filter (${target.name}); use --test <target> or add a --list check`,
        );
        assert.ok(target.pkg, `${entry.name}: cargo test target ${target.name} needs -p <crate>`);
        const crateDir = crates.get(target.pkg);
        assert.ok(crateDir, `${entry.name}: unknown workspace crate ${target.pkg}`);
        const singleFile = new URL(`${crateDir}/tests/${target.name}.rs`, ROOT_URL);
        const dirMain = new URL(`${crateDir}/tests/${target.name}/main.rs`, ROOT_URL);
        let exists = false;
        for (const candidate of [singleFile, dirMain]) {
          try {
            await access(candidate);
            exists = true;
          } catch {
            // Try the next layout.
          }
        }
        assert.ok(
          exists,
          `${entry.name}: missing integration test ${crateDir}/tests/${target.name}.rs`,
        );
        checked += 1;
      }
    }

    assert.ok(checked > 0, "expected at least one explicit Rust test target in workflows");
    assert.deepEqual(
      parseCargoTestTargets(
        [
          "      - run: |",
          "          cargo test --package=srcmap-sourcemap \\",
          "            --test conformance",
          "      - run: echo disabled # cargo test -p srcmap-sourcemap --test ghost",
          "      - run: cargo test -p srcmap-cli --test cli typo::validate_valid_json -- --exact",
        ].join("\n"),
      ),
      [
        { kind: "integration", pkg: "srcmap-sourcemap", name: "conformance" },
        { kind: "integration", pkg: "srcmap-cli", name: "cli" },
        {
          kind: "exact",
          pkg: "srcmap-cli",
          name: "cargo test -p srcmap-cli --test cli typo::validate_valid_json -- --exact",
        },
      ],
    );
  });

  it("keeps every workflow and package.json node --test path valid and wired", async () => {
    const packageJson = JSON.parse(await readFile(PACKAGE_JSON_URL, "utf8"));
    const workflowNodeTargets = new Set();

    for (const entry of await workflowFiles()) {
      const workflow = await readFile(new URL(entry.name, WORKFLOWS_URL), "utf8");
      for (const file of parseWorkflowNodeTestFiles(workflow)) {
        await access(new URL(file, ROOT_URL));
        workflowNodeTargets.add(file);
      }
    }

    assert.deepEqual(
      parseWorkflowNodeTestFiles(
        "      - run: echo disabled # node --test scripts/check-comment-quality.test.mjs\n",
      ),
      [],
    );

    const testJsFiles = parseNodeTestFilesFromScript(packageJson.scripts["test:js"]);
    const coverageJsFiles = parseNodeTestFilesFromScript(packageJson.scripts["coverage:js"]);
    assert.ok(testJsFiles.length > 0, "expected node --test targets in test:js");
    assert.ok(coverageJsFiles.length > 0, "expected node --test targets in coverage:js");

    for (const file of [...testJsFiles, ...coverageJsFiles]) {
      await access(new URL(file, ROOT_URL));
    }

    const githubScripts = await readdir(new URL(".github/scripts/", ROOT_URL), {
      withFileTypes: true,
    });
    for (const entry of githubScripts) {
      if (entry.isFile() && entry.name.endsWith(".test.mjs")) {
        const rel = `.github/scripts/${entry.name}`;
        assert.ok(testJsFiles.includes(rel), `${rel} must be wired into package.json test:js`);
      }
    }

    const rootScripts = await readdir(new URL("scripts/", ROOT_URL), { withFileTypes: true });
    for (const entry of rootScripts) {
      if (entry.isFile() && entry.name.endsWith(".test.mjs")) {
        const rel = `scripts/${entry.name}`;
        assert.ok(
          testJsFiles.includes(rel) || workflowNodeTargets.has(rel),
          `${rel} must be wired into CI or package.json test:js`,
        );
      }
    }
  });
});
