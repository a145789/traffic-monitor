import { readFileSync, existsSync, mkdirSync } from "fs";
import { execFileSync } from "child_process";

const tag = process.argv[2] || "";

const cargoToml = readFileSync("Cargo.toml", "utf-8");
const versionMatch = cargoToml.match(/^version\s*=\s*"(.+)"/m);
if (!versionMatch) {
  console.error("Cannot read version from Cargo.toml");
  process.exit(1);
}
const baseVersion = versionMatch[1];
let taggedVersion = baseVersion;
if (tag) {
  const ts = Math.floor(Date.now() / 1000).toString(36).slice(-6);
  taggedVersion = `${baseVersion}-${tag}${ts}`;
}

function findISCC(): string | null {
  // 仅查标准安装路径与 PATH，禁止硬编码个人路径。
  const candidates = [
    "C:\\Program Files\\Inno Setup 7\\ISCC.exe",
    "C:\\Program Files (x86)\\Inno Setup 7\\ISCC.exe",
  ];
  for (const p of candidates) {
    if (existsSync(p)) return p;
  }
  try {
    return execFileSync("where", ["ISCC.exe"], { encoding: "utf-8" }).trim().split(/\r?\n/)[0];
  } catch {
    return null;
  }
}

const iscc = findISCC();
if (!iscc) {
  console.error("Inno Setup not found. Install it from https://jrsoftware.org/isinfo.php");
  process.exit(1);
}

// TRAFFIC_MONITOR_DEV_BUILD 为开发版唯一真值源（build.rs → config::DEV_BUILD）：
// 带 tag 时经构建期环境变量与 ISPP /D 注入，全程不改写受跟踪文件；常规打包显式删除避免继承外部环境。
const buildEnv = { ...process.env };
if (tag) {
  console.log(`Building dev version: ${baseVersion} → ${taggedVersion}`);
  buildEnv.TRAFFIC_MONITOR_DEV_BUILD = "1";
  buildEnv.TRAFFIC_MONITOR_VERSION_OVERRIDE = taggedVersion;
} else {
  delete buildEnv.TRAFFIC_MONITOR_DEV_BUILD;
  delete buildEnv.TRAFFIC_MONITOR_VERSION_OVERRIDE;
}

console.log("Building release...");
execFileSync("cargo", ["build", "--release", "--locked"], { stdio: "inherit", env: buildEnv });

if (!existsSync("Output")) {
  mkdirSync("Output");
}

console.log("Compiling installer...");
const isccArgs = tag ? [`/DAppVersionOverride=${taggedVersion}`, "installer.iss"] : ["installer.iss"];
execFileSync(iscc, isccArgs, { stdio: "inherit" });

console.log(`\nDone! Installer: Output\\TrafficMonitor-Setup-${taggedVersion}.exe`);
if (tag) console.log(`Version: ${taggedVersion}`);
