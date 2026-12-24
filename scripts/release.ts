import { readFileSync, writeFileSync } from "fs";
import { execSync, execFileSync } from "child_process";

const newVersion = process.argv[2];
if (!newVersion) {
  console.error("Usage: bun release.ts <version>");
  console.error("Example: bun release.ts 0.2.0");
  process.exit(1);
}

const semverRegex = /^\d+\.\d+\.\d+$/;
if (!semverRegex.test(newVersion)) {
  console.error(`Error: Invalid version format "${newVersion}". Expected semver format: x.y.z`);
  process.exit(1);
}

console.log("Checking current branch...");
const currentBranch = execSync("git rev-parse --abbrev-ref HEAD", { encoding: "utf-8" }).trim();
if (currentBranch !== "main") {
  console.error(`Error: Release must be run on the main branch, but current branch is "${currentBranch}".`);
  console.error("Please switch to main first: git checkout main");
  process.exit(1);
}

// 发版前须确认本地 main 与 origin/main 完全同步，避免改写版本后才在 push 失败。
console.log("Checking local main is in sync with remote...");
execSync("git fetch origin main", { stdio: "inherit" });
const ahead = execSync("git rev-list --count origin/main..main", { encoding: "utf-8" }).trim();
const behind = execSync("git rev-list --count main..origin/main", { encoding: "utf-8" }).trim();
if (ahead !== "0" || behind !== "0") {
  console.error(`Error: local main and origin/main are not in sync (ahead=${ahead}, behind=${behind}).`);
  console.error("Run `git pull --ff-only origin main` (or push local commits) before releasing.");
  process.exit(1);
}

console.log("Checking git status...");
const gitStatus = execSync("git status --porcelain", { encoding: "utf-8" }).trim();
if (gitStatus) {
  console.error("Error: Git working directory is not clean. Please commit or stash your changes first.");
  console.error(gitStatus);
  process.exit(1);
}

console.log("Checking version increment...");
const currentVersion = readFileSync("Cargo.toml", "utf-8").match(/^version\s*=\s*"(\d+\.\d+\.\d+)"/m)?.[1];
if (!currentVersion) {
  console.error("Error: Cannot read current version from Cargo.toml");
  process.exit(1);
}
const [curMajor, curMinor, curPatch] = currentVersion.split(".").map(Number);
const [newMajor, newMinor, newPatch] = newVersion.split(".").map(Number);
if (newMajor < curMajor || (newMajor === curMajor && newMinor < curMinor) || (newMajor === curMajor && newMinor === curMinor && newPatch <= curPatch)) {
  console.error(`Error: New version (${newVersion}) must be greater than current version (${currentVersion})`);
  process.exit(1);
}

console.log("Checking tag does not exist...");
try {
  execSync(`git rev-parse v${newVersion}`, { encoding: "utf-8", stdio: "pipe" });
  console.error(`Error: Tag v${newVersion} already exists`);
  process.exit(1);
} catch {
  // Tag does not exist locally, continue checking remote
}
const remoteTag = execFileSync("git", ["ls-remote", "--tags", "origin", `refs/tags/v${newVersion}`], {
  encoding: "utf-8",
}).trim();
if (remoteTag) {
  console.error(`Error: Tag v${newVersion} already exists on origin`);
  process.exit(1);
}

console.log("Checking version consistency...");
const issVersion = readFileSync("installer.iss", "utf-8").match(/^AppVersion=(.+)$/m)?.[1]?.trim();
if (!issVersion) {
  console.error("Error: Cannot read AppVersion from installer.iss");
  process.exit(1);
}
if (issVersion !== currentVersion) {
  console.error(`Error: Version mismatch (Cargo.toml=${currentVersion}, installer.iss=${issVersion}). Align them before release.`);
  process.exit(1);
}

// 门禁须在改版本前执行：改 Cargo.toml 后锁即过期，--locked 会失败。
console.log("Running clippy...");
execSync("cargo clippy --all-targets --locked -- -D warnings", { stdio: "inherit" });

console.log("Running tests...");
execSync("cargo test --locked", { stdio: "inherit" });

console.log("Checking formatting...");
execSync("cargo fmt -- --check", { stdio: "inherit" });

try {
  console.log(`Updating Cargo.toml to ${newVersion}...`);
  let cargo = readFileSync("Cargo.toml", "utf-8");
  cargo = cargo.replace(/^version\s*=\s*".*"/m, `version = "${newVersion}"`);
  writeFileSync("Cargo.toml", cargo);

  console.log(`Updating installer.iss to ${newVersion}...`);
  let iss = readFileSync("installer.iss", "utf-8");
  iss = iss.replace(/^AppVersion=.*/m, `AppVersion=${newVersion}`);
  writeFileSync("installer.iss", iss);

  console.log("Updating Cargo.lock...");
  execSync("cargo update --workspace", { stdio: "inherit" });

  // 改锁后仅执行一次 release 构建并核验导入表：cargo update --workspace 只同步根包版本元数据。
  console.log("Building release (post-lock)...");
  execSync("cargo build --release --locked", { stdio: "inherit" });

  console.log("Checking release imports...");
  execFileSync(
    "powershell",
    ["-NoProfile", "-ExecutionPolicy", "Bypass", "-File", "scripts/check-imports.ps1"],
    { stdio: "inherit" },
  );
} catch (err) {
  console.error("Version bump or post-lock verification failed; restoring Cargo.toml, installer.iss, Cargo.lock...");
  try {
    execFileSync("git", ["checkout", "--", "Cargo.toml", "installer.iss", "Cargo.lock"], { stdio: "inherit" });
  } catch {
    console.error("Rollback failed; please inspect `git status` and restore manually.");
  }
  console.error(err);
  process.exit(1);
}

console.log("Creating git commit...");
execSync("git add Cargo.toml installer.iss Cargo.lock", { stdio: "inherit" });
execFileSync("git", ["commit", "-m", `release: v${newVersion}`], { stdio: "inherit" });

console.log(`Creating tag v${newVersion}...`);
execFileSync("git", ["tag", `v${newVersion}`], { stdio: "inherit" });

// 单条命令仅推送 main 与本次 tag；失败后勿重跑脚本，按提示手工续推。
console.log("Pushing commit and tag to remote...");
try {
  execSync(`git push origin main v${newVersion}`, { stdio: "inherit" });
} catch {
  console.error(`Push failed after commit and tag v${newVersion} were created locally.`);
  console.error(`To resume, run manually: git push origin main v${newVersion}`);
  process.exit(1);
}

console.log(`\nVersion v${newVersion} released and tag pushed successfully!`);
console.log("GitHub Actions will build the binaries and publish the release.");
