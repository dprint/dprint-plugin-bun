/**
 * Checks for a new Bun release and, when there is one, bumps the
 * dependency and runs the checks. It doesn't commit or publish anything: the
 * daily maintenance automation runs it locally, then does any fixing, review,
 * PR and release itself.
 *
 * Exits with code 1 when the checks fail after a bump.
 */
import { $, CargoToml, semver } from "automation";
import { Octokit } from "octokit";

const rootDirPath = $.path(import.meta.dirname!).parentOrThrow();
const cargoToml = new CargoToml(rootDirPath.join("Cargo.toml"));
const cargoTomlVersion = getCargoTomlBunVersion(cargoToml.text());

$.logStep("Getting latest version...");
const latestTag = await getLatestTag();
if (semver.compare(latestTag.version, cargoTomlVersion.version) <= 0) {
  $.log("No new update found. Exiting.");
  Deno.exit(0);
}

$.log("Found new version.");

$.logStep("Updating rust-toolchain.toml...");
await updateRustToolchain(latestTag.tag);

$.logStep("Updating Cargo.toml...");
const isPatchBump = cargoTomlVersion.version.major === latestTag.version.major
  && cargoTomlVersion.version.minor === latestTag.version.minor;
const fromVersion = semver.format(cargoTomlVersion.version);
const toVersion = semver.format(latestTag.version);
cargoToml.replaceAll(
  `version = "${fromVersion}"\nrev = "${cargoTomlVersion.rev}"`,
  `version = "${toVersion}"\nrev = "${latestTag.rev}"`,
);

// a failing check is left for the maintenance automation to fix, and it also
// reviews every minor bump for new or changed options, so this only reports.
$.logStep("Running setup and checks (test + clippy + wasm build + npm test)...");
const checks = await runChecks();
const summary = `Updated Bun ${fromVersion} -> ${toVersion} (${isPatchBump ? "patch" : "minor"}).`;
if (!checks.passed) {
  $.log(checks.output);
  $.logError("Error", `${summary} Checks failed.`);
  Deno.exit(1);
}
$.log(`${summary} Checks passed.`);

// the setup and the checks a release has to pass. clippy denies warnings like
// CI does, and the wasm release build and the test of the npm package are
// included because that is what actually ships.
// `inheritPiped` + `captureCombined` streams the output live while also
// capturing it for the summary at the end.
async function runChecks(): Promise<{ passed: boolean; output: string }> {
  const results = [];
  for (const command of checkCommands()) {
    const result = await capture(command());
    results.push(result);
    // nothing builds when Bun's source could not be prepared
    if (result.code !== 0 && results.length === 1) {
      break;
    }
  }
  const failures = results.filter((r) => r.code !== 0);
  return {
    passed: failures.length === 0,
    output: failures.map((r) => r.combined).join("\n\n"),
  };
}

function capture(command: ReturnType<typeof $>) {
  return command
    .stdout("inheritPiped")
    .stderr("inheritPiped")
    .captureCombined()
    .noThrow();
}

// a function (not a top-level const) so it is hoisted -- `runChecks` is called
// from top-level code above before a const declared here would be initialized.
function checkCommands() {
  const npmDir = rootDirPath.join("deployment/npm");
  return [
    // checks out the new commit of Bun and prepares it
    () => $`deno run -A scripts/setup.ts`,
    () => $`cargo test`,
    () => $`cargo clippy --all-targets --all-features -- -D warnings`,
    () => $`cargo build --target wasm32-unknown-unknown --features wasm --release`,
    () => $`npm install && node setup.js && npm run test`.cwd(npmDir),
  ];
}

function getCargoTomlBunVersion(text: string) {
  const match = text.match(/\[package\.metadata\.bun\]\s*version = "([^"]+)"\s*rev = "([0-9a-f]{40})"/);
  if (match == null) {
    throw new Error("Could not find the version and the rev of Bun in Cargo.toml.");
  }
  $.logLight("Found version in Cargo.toml:", match[1]);
  return {
    version: semver.parse(match[1]),
    rev: match[2],
  };
}

async function getLatestTag() {
  const client = new Octokit({ auth: Deno.env.get("GITHUB_TOKEN") });
  const tags = await client.paginate("GET /repos/{owner}/{repo}/tags", {
    owner: "oven-sh",
    repo: "bun",
    per_page: 100,
  });
  const versionWithTag = tags
    .filter(tag => /^bun-v[0-9]+\.[0-9]+\.[0-9]+$/.test(tag.name))
    .map(tag => ({ tag: tag.name, rev: tag.commit.sha, version: semver.parse(tag.name.replace(/^bun-v/, "")) }));
  versionWithTag.sort((a, b) => semver.compare(a.version, b.version));
  const latestTag = versionWithTag.at(-1);
  if (latestTag == null) {
    throw new Error("Could not find tag.");
  }
  $.logLight("Latest tag:", latestTag.tag);
  return latestTag;
}

// Bun's crates use unstable features, so they only build with Bun's toolchain
async function updateRustToolchain(tag: string) {
  const client = new Octokit({ auth: Deno.env.get("GITHUB_TOKEN") });
  const response = await client.rest.repos.getContent({
    owner: "oven-sh",
    repo: "bun",
    path: "rust-toolchain.toml",
    ref: tag,
  });
  if (!("content" in response.data)) {
    throw new Error("Could not fetch rust-toolchain.toml from bun repo.");
  }
  const content = atob(response.data.content);
  const match = content.match(/channel\s*=\s*"([^"]+)"/);
  if (match == null) {
    throw new Error("Could not find channel in bun's rust-toolchain.toml.");
  }
  const bunChannel = match[1];
  const toolchainPath = rootDirPath.join("rust-toolchain.toml");
  const localContent = toolchainPath.readTextSync();
  const localMatch = localContent.match(/channel\s*=\s*"([^"]+)"/);
  if (localMatch == null) {
    throw new Error("Could not find channel in local rust-toolchain.toml.");
  }
  if (localMatch[1] !== bunChannel) {
    $.log(`Updating Rust toolchain: ${localMatch[1]} -> ${bunChannel}`);
    toolchainPath.writeTextSync(localContent.replace(localMatch[0], `channel = "${bunChannel}"`));
  } else {
    $.log(`Rust toolchain already at ${bunChannel}.`);
  }
}
