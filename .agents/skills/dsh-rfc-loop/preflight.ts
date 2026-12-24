#!/usr/bin/env bun
/**
 * preflight.ts — dsh-rfc-loop 只读预检（仅在系统 tmpdir 创建/删除输出捕获文件）。
 * 用法：bun .agents/skills/dsh-rfc-loop/preflight.ts [--repo <path>]
 * 退出码：0 = PREFLIGHT: OK；2 = PREFLIGHT: STOP（原样交用户，勿自行修复）。
 * 硬失败进 STOPS，软风险进 WARNS。
 */
import {
  closeSync,
  existsSync,
  openSync,
  readFileSync,
  readdirSync,
  statSync,
  unlinkSync,
} from "node:fs";
import { basename, join, resolve } from "node:path";
import { tmpdir } from "node:os";

const STOP_EXIT = 2;

const stops: string[] = [];
const warns: string[] = [];
const infos: string[] = [];

// ---------- 0. 定位仓库 ----------
const repoFlagIndex = process.argv.indexOf("--repo");
const repoRoot = resolve(
  repoFlagIndex >= 0 && process.argv[repoFlagIndex + 1]
    ? process.argv[repoFlagIndex + 1]
    : join(import.meta.dir, "..", "..", ".."),
);

const normalize = (p: string) => resolve(p).replace(/[\\/]+$/, "").toLowerCase();

/**
 * 通过临时文件重定向捕获 git 输出：DSH 受限沙箱禁用管道（`stdio: 'pipe'` 会 EPERM）。
 */
let gitSeq = 0;
function git(args: string[]): { code: number; out: string } {
  const captureFile = join(tmpdir(), `dsh-rfc-loop-preflight-${process.pid}-${gitSeq++}.log`);
  let code = 1;
  let spawnError = "";
  let fd = -1;
  try {
    fd = openSync(captureFile, "w");
  } catch (err) {
    return { code: 127, out: `cannot create capture file: ${String(err)}` };
  }
  try {
    const proc = Bun.spawnSync({
      cmd: ["git", "-C", repoRoot, ...args],
      stdin: "ignore",
      stdout: fd,
      stderr: fd,
    });
    code = proc.exitCode ?? 1;
  } catch (err) {
    code = 127;
    spawnError = String(err);
  } finally {
    closeSync(fd);
  }
  let out = "";
  try {
    out = readFileSync(captureFile, "utf8");
  } catch {
    /* 读不回来就当空输出，由 code 决定成败 */
  }
  try {
    unlinkSync(captureFile);
  } catch {
    /* 临时文件删不掉不影响判定 */
  }
  if (spawnError) out = spawnError;
  return { code, out };
}

const firstLine = (text: string): string => (text.split(/\r?\n/)[0] ?? "").trim();
const nonEmptyLines = (text: string): string[] =>
  text
    .split(/\r?\n/)
    .map((line) => line.trim())
    .filter((line) => line !== "");

function walkFiles(dir: string, predicate: (name: string) => boolean, out: string[] = []): string[] {
  for (const entry of readdirSync(dir, { withFileTypes: true })) {
    const full = join(dir, entry.name);
    if (entry.isDirectory()) walkFiles(full, predicate, out);
    else if (entry.isFile() && predicate(entry.name)) out.push(full);
  }
  return out;
}

const relFromRoot = (absolute: string): string =>
  absolute.slice(repoRoot.length).replace(/^[\\/]+/, "").replace(/\\/g, "/");

// ---------- 1. git 可用，且脚本根 == 仓库根 ----------
const gitVersion = git(["--version"]);
if (gitVersion.code !== 0) {
  stops.push("git not runnable (is it on PATH?)");
} else {
  const top = git(["rev-parse", "--show-toplevel"]);
  if (top.code !== 0) {
    stops.push(`not a git repository: ${repoRoot}`);
  } else if (normalize(firstLine(top.out)) !== normalize(repoRoot)) {
    stops.push(`git top-level (${firstLine(top.out)}) != script root (${repoRoot})`);
  }
}

if (!existsSync(join(repoRoot, "Cargo.toml"))) {
  stops.push("Cargo.toml not found at repo root (wrong repo?)");
}

// ---------- 2. 没有进行中的 git 操作 ----------
const gitDir = join(repoRoot, ".git");
const gitDirIsFile = existsSync(gitDir) && statSync(gitDir).isFile();
if (gitDirIsFile) {
  warns.push(".git is a file (linked worktree / submodule); in-progress operation markers were not checked");
} else if (!existsSync(gitDir)) {
  stops.push(".git not found at repo root");
} else {
  for (const marker of [
    "rebase-merge",
    "rebase-apply",
    "MERGE_HEAD",
    "CHERRY_PICK_HEAD",
    "REVERT_HEAD",
    "BISECT_LOG",
  ]) {
    if (existsSync(join(gitDir, marker))) stops.push(`git operation in progress: .git/${marker}`);
  }
}

// ---------- 3. 在 main 上 ----------
const branch = firstLine(git(["rev-parse", "--abbrev-ref", "HEAD"]).out);
if (branch !== "main") stops.push(`current branch is '${branch || "<unknown>"}', expected 'main'`);

// ---------- 4. 记录 base sha ----------
const baseSha = firstLine(git(["rev-parse", "HEAD"]).out);
if (!/^[0-9a-f]{40}$/i.test(baseSha)) stops.push("cannot resolve HEAD");

// ---------- 5. 工作区干净（含未跟踪文件） ----------
const statusLines = nonEmptyLines(git(["status", "--porcelain"]).out);
if (statusLines.length > 0) {
  stops.push(`working tree not clean: ${statusLines.length} entries`);
  for (const line of statusLines.slice(0, 20)) infos.push(`dirty: ${line}`);
}

// ---------- 6. 只有这一个 worktree ----------
const worktreeCount = nonEmptyLines(git(["worktree", "list", "--porcelain"]).out).filter((line) =>
  line.startsWith("worktree "),
).length;
if (worktreeCount > 1) warns.push(`more than one worktree registered (${worktreeCount})`);

// ---------- 7. 待办笔记 ----------
const rfcRoot = join(repoRoot, "docs", "rfc");
const todos: string[] = [];

if (!existsSync(rfcRoot)) {
  stops.push("docs/rfc not found");
} else {
  try {
    const mdFiles = walkFiles(rfcRoot, (name) => name.toLowerCase().endsWith(".md")).sort();
    for (const file of mdFiles) {
      const rel = relFromRoot(file);
      // 只认 docs/rfc/<会话目录>/ 下的笔记；README.md 等根说明文件不是待办
      if (!/^docs\/rfc\/[^/]+\/.+\.md$/i.test(rel)) continue;
      const text = readFileSync(file, "utf8");
      const proposed = text
        .split(/\r?\n/)
        .some((line) => /^Status:\s*proposed\b/i.test(line.trim()));
      if (!proposed) continue;

      todos.push(rel);

      for (const heading of ["提案", "明确不在本次范围", "验收标准"]) {
        if (!text.includes(heading)) warns.push(`note lacks section '${heading}': ${rel}`);
      }
    }
  } catch (err) {
    stops.push(`failed to scan docs/rfc: ${String(err)}`);
  }
  if (todos.length === 0 && !stops.some((s) => s.startsWith("failed to scan"))) {
    stops.push('no RFC note with "Status: proposed" found (nothing to do)');
  }
}

// ---------- 8. 账本目录必须已被 git 忽略 ----------
// 账本写在仓库根下，靠 .gitignore 保证它既不进提交、也不会让「工作区干净」这条预检失真。
const ledgerRel = ".dsh-rfc-loop-temp/ledger.md";
const ignoreCheck = git(["check-ignore", "-q", "--", ledgerRel]);
if (ignoreCheck.code !== 0) {
  stops.push(
    ".dsh-rfc-loop-temp/ is not git-ignored: add '.dsh-rfc-loop-temp/' to .gitignore and commit it " +
      "(a stray ledger dir would otherwise break the clean-tree precondition)",
  );
}
if (existsSync(join(repoRoot, ".dsh-rfc-loop-temp", "ledger.md"))) {
  infos.push(`ledger exists: ${ledgerRel} (check it for unfinished RFCs before starting)`);
}

// ---------- 输出 ----------
if (stops.length > 0) {
  console.log("PREFLIGHT: STOP");
  for (const stop of stops) console.log(`STOP: ${stop}`);
  for (const warn of warns) console.log(`WARN: ${warn}`);
  for (const info of infos) console.log(`INFO: ${info}`);
  process.exit(STOP_EXIT);
}

console.log("PREFLIGHT: OK");
console.log(`REPO=${repoRoot}`);
console.log(`BRANCH=${branch}`);
console.log(`BASE_SHA=${baseSha}`);
console.log(`TODO_COUNT=${todos.length}`);
todos.forEach((todo, index) => console.log(`TODO[${index + 1}]=${todo}`));
console.log(`LEDGER=${ledgerRel}`);

if (todos.length > 0) {
  const slug = basename(todos[0]).replace(/\.md$/i, "");
  console.log(`NEXT_BRANCH=rfc/${slug}`);
}

for (const warn of warns) console.log(`WARN: ${warn}`);
for (const info of infos) console.log(`INFO: ${info}`);

console.log("--- paste into ledger ---");
console.log("# dsh-rfc-loop ledger");
console.log(`- base: ${baseSha}`);
console.log(`- started from branch: ${branch}`);
for (const todo of todos) {
  console.log(`- todo: ${todo} -> rfc/${basename(todo).replace(/\.md$/i, "")}`);
}

process.exit(0);
