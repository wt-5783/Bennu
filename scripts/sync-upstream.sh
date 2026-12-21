#!/usr/bin/env bash
# 自动同步上游 nsjsv/Bennu 的更新到本 ARM64 维护分支（arm64），
# 并在发现上游新 Release（默认包含 rc/预发布版）时自动合并、打 arm64-v<上游版本>-<修订号> 标签并发布 GitHub Release。
#
# 既可在 GitHub Actions（.github/workflows/sync-upstream.yml）里定时运行，
# 也可在本地仓库直接手动执行：
#   ./scripts/sync-upstream.sh
#   INCLUDE_PRERELEASES=false ./scripts/sync-upstream.sh  # 仅跟正式版
#   FORCE_RELEASE=true ./scripts/sync-upstream.sh         # 在同一上游版本上追加新的 arm64 修订发布
#   DRY_RUN=true ./scripts/sync-upstream.sh               # 仅演练，不推送、不创建 Release
set -euo pipefail

UPSTREAM_REPO="${UPSTREAM_REPO:-nsjsv/Bennu}"
FORK_REPO="${FORK_REPO:-wt-5783/Bennu}"
ARM64_BRANCH="${ARM64_BRANCH:-arm64}"
TARGET_TAG="${TARGET_TAG:-}"
INCLUDE_PRERELEASES="${INCLUDE_PRERELEASES:-true}"
FORCE_RELEASE="${FORCE_RELEASE:-false}"
DRY_RUN="${DRY_RUN:-false}"
OPEN_ISSUE_ON_CONFLICT="${OPEN_ISSUE_ON_CONFLICT:-false}"

REPO_ROOT="$(git rev-parse --show-toplevel)"
cd "$REPO_ROOT"

if [ -n "$(git status --porcelain)" ]; then
  echo "✘ 工作区存在未提交的改动，请先提交或暂存后再运行同步脚本。" >&2
  exit 1
fi

open_or_comment_issue() {
  local title="$1"
  local body="$2"
  if [ "$OPEN_ISSUE_ON_CONFLICT" != "true" ] || ! command -v gh >/dev/null 2>&1; then
    return 0
  fi
  local has_issues
  has_issues="$(gh repo view "$FORK_REPO" --json hasIssuesEnabled --jq '.hasIssuesEnabled' 2>/dev/null || echo false)"
  if [ "$has_issues" != "true" ]; then
    echo "  ℹ️  仓库 ${FORK_REPO} 未开启 Issues，跳过自动提 Issue（${title}）。" >&2
    return 0
  fi
  local existing
  existing="$(gh issue list -R "$FORK_REPO" --state open --search "in:title \"${title}\"" --json number --jq '.[0].number // empty' 2>/dev/null || true)"
  if [ -n "$existing" ]; then
    gh issue comment "$existing" -R "$FORK_REPO" --body "$body" || true
  else
    gh issue create -R "$FORK_REPO" --title "$title" --body "$body" || true
  fi
}

echo "==> [1/5] 配置并拉取上游 (${UPSTREAM_REPO}) 与远程 (origin)"
UPSTREAM_URL="https://github.com/${UPSTREAM_REPO}.git"
if git remote get-url upstream >/dev/null 2>&1; then
  git remote set-url upstream "$UPSTREAM_URL"
else
  git remote add upstream "$UPSTREAM_URL"
fi

git fetch upstream --tags --prune
git fetch origin --tags --prune

echo "==> [2/5] 镜像上游 main / stable / preview 分支到 origin（尽力同步）"
for branch in main stable preview; do
  if ! git show-ref --verify --quiet "refs/remotes/upstream/${branch}"; then
    continue
  fi
  upstream_sha="$(git rev-parse "refs/remotes/upstream/${branch}")"
  origin_sha="$(git rev-parse "refs/remotes/origin/${branch}" 2>/dev/null || true)"
  if [ "$upstream_sha" = "$origin_sha" ]; then
    echo "  ✔ ${branch} 已与上游一致 (${upstream_sha:0:8})"
    continue
  fi
  if [ "$DRY_RUN" = "true" ]; then
    echo "  [DRY_RUN] 将推进 origin/${branch}: ${origin_sha:0:8} -> ${upstream_sha:0:8}"
    continue
  fi
  if push_err="$(git push origin "refs/remotes/upstream/${branch}:refs/heads/${branch}" 2>&1)"; then
    echo "  ✔ 已同步 origin/${branch} -> ${upstream_sha:0:8}"
  else
    echo "  ⚠️  同步 origin/${branch} 失败（若上游修改了 .github/workflows/*，需配置带 workflow 权限的 SYNC_TOKEN）："
    echo "$push_err" | sed 's/^/      /'
  fi
done

echo "==> [3/5] 检测上游最新 Release (include_prereleases=${INCLUDE_PRERELEASES})"
IS_PRERELEASE="false"
if [ -z "$TARGET_TAG" ]; then
  DETECTED_LINE="$(python3 - "$UPSTREAM_REPO" "$INCLUDE_PRERELEASES" <<'PY'
import json, os, re, subprocess, sys, urllib.request

repo = sys.argv[1]
include_pre = sys.argv[2].lower() == "true"

def parse_ver(tag):
    m = re.match(r'^v?(\d+)\.(\d+)\.(\d+)(?:-(alpha|beta|rc)\.?(\d+))?$', tag)
    if not m:
        return None
    major, minor, patch = int(m.group(1)), int(m.group(2)), int(m.group(3))
    stage = m.group(4)
    num = int(m.group(5)) if m.group(5) else 0
    stage_rank = {"alpha": 1, "beta": 2, "rc": 3, None: 4}.get(stage, 0)
    return (major, minor, patch, stage_rank, num)

headers = {"User-Agent": "bennu-arm64-sync", "Accept": "application/vnd.github+json"}
token = os.environ.get("GH_TOKEN") or os.environ.get("GITHUB_TOKEN")
if token:
    headers["Authorization"] = f"Bearer {token}"

try:
    url = f"https://api.github.com/repos/{repo}/releases?per_page=20"
    req = urllib.request.Request(url, headers=headers)
    with urllib.request.urlopen(req, timeout=15) as r:
        releases = json.load(r)
    candidates = []
    for rel in releases:
        if rel.get("draft"):
            continue
        is_pre = bool(rel.get("prerelease"))
        if not include_pre and is_pre:
            continue
        tag = rel.get("tag_name") or ""
        key = parse_ver(tag)
        if key is not None:
            candidates.append((key, tag, is_pre))
    if candidates:
        candidates.sort(key=lambda x: x[0], reverse=True)
        _, tag, is_pre = candidates[0]
        print(f"{tag} {'true' if is_pre else 'false'}")
        sys.exit(0)
except Exception as e:
    print(f"# api fallback: {e}", file=sys.stderr)

# 回退：从已拉取的本地上游 git tags 按语义化版本选最新标签
out = subprocess.check_output(["git", "tag", "-l", "v*"], text=True)
candidates = []
for tag in out.splitlines():
    tag = tag.strip()
    key = parse_ver(tag)
    if key is None:
        continue
    is_pre = "-" in tag
    if not include_pre and is_pre:
        continue
    candidates.append((key, tag, is_pre))
if candidates:
    candidates.sort(key=lambda x: x[0], reverse=True)
    _, tag, is_pre = candidates[0]
    print(f"{tag} {'true' if is_pre else 'false'}")
PY
)"
  TARGET_TAG="${DETECTED_LINE%% *}"
  IS_PRERELEASE="${DETECTED_LINE##* }"
else
  if [[ "$TARGET_TAG" == *-* ]]; then
    IS_PRERELEASE="true"
  fi
fi

if [ -z "$TARGET_TAG" ]; then
  echo "✘ 无法获取上游最新 Release tag。" >&2
  exit 1
fi

if ! git rev-parse --verify --quiet "refs/tags/${TARGET_TAG}" >/dev/null; then
  echo "✘ 本地未找到上游标签 ${TARGET_TAG}。" >&2
  exit 1
fi

echo "  上游最新版本: ${TARGET_TAG} (prerelease=${IS_PRERELEASE})"

# 计算当前上游版本是否已经发布过 arm64-<TARGET_TAG>-* 标签
EXISTING_REV=0
while IFS= read -r tag; do
  [ -n "$tag" ] || continue
  rev="${tag##*-}"
  if [[ "$rev" =~ ^[0-9]+$ ]] && [ "$rev" -gt "$EXISTING_REV" ]; then
    EXISTING_REV="$rev"
  fi
done < <(git tag -l "arm64-${TARGET_TAG}-*")

if [ "$EXISTING_REV" -gt 0 ] && [ "$FORCE_RELEASE" != "true" ]; then
  echo "  ✔ 当前已存在 arm64-${TARGET_TAG}-${EXISTING_REV}，无需新发布。"
  exit 0
fi

NEXT_REV=$((EXISTING_REV + 1))
NEW_TAG="arm64-${TARGET_TAG}-${NEXT_REV}"
echo "  计划发布标签: ${NEW_TAG}"

echo "==> [4/5] 合并上游 ${TARGET_TAG} 到 ${ARM64_BRANCH} 分支"
if git show-ref --verify --quiet "refs/heads/${ARM64_BRANCH}"; then
  git checkout "${ARM64_BRANCH}"
else
  git checkout -b "${ARM64_BRANCH}" "origin/${ARM64_BRANCH}"
fi

if git show-ref --verify --quiet "refs/remotes/origin/${ARM64_BRANCH}"; then
  git merge --ff-only "origin/${ARM64_BRANCH}"
fi

if git merge-base --is-ancestor "refs/tags/${TARGET_TAG}" HEAD; then
  echo "  ✔ ${ARM64_BRANCH} 已包含上游 ${TARGET_TAG}。"
else
  echo "  -> 正在合并 ${TARGET_TAG} 到 ${ARM64_BRANCH}..."
  if ! git merge --no-edit -m "chore(sync): merge upstream ${TARGET_TAG}" "refs/tags/${TARGET_TAG}"; then
    CONFLICT_FILES="$(git diff --name-only --diff-filter=U || true)"
    git merge --abort || true
    echo "✘ 合并上游 ${TARGET_TAG} 时发生冲突：" >&2
    echo "$CONFLICT_FILES" >&2

    open_or_comment_issue \
      "ARM64 自动同步冲突: ${TARGET_TAG}" \
      "自动同步上游 \`${UPSTREAM_REPO}\` 的 \`${TARGET_TAG}\` 到 \`${ARM64_BRANCH}\` 分支时发生合并冲突，需要手动解决。

冲突文件：
\`\`\`
${CONFLICT_FILES}
\`\`\`

本地解决步骤：
\`\`\`bash
cd ~/Projects/Bennu
git fetch upstream --tags
git checkout ${ARM64_BRANCH}
git merge ${TARGET_TAG}
# 解决冲突并运行 cargo test -p bennu-confine -p bennu-decoder 后：
git commit
./scripts/sync-upstream.sh
\`\`\`"
    exit 1
  fi
  echo "  ✔ 成功合并上游 ${TARGET_TAG}。"
fi

echo "==> [5/5] 推送 ${ARM64_BRANCH} 分支并发布 Release ${NEW_TAG}"
if [ "$DRY_RUN" = "true" ]; then
  echo "  [DRY_RUN] 将推送 ${ARM64_BRANCH}、创建标签 ${NEW_TAG} 并发布 GitHub Release (prerelease=${IS_PRERELEASE})。"
  exit 0
fi

if ! push_err="$(git push origin "${ARM64_BRANCH}" 2>&1)"; then
  echo "✘ 推送 ${ARM64_BRANCH} 失败：" >&2
  echo "$push_err" >&2
  if echo "$push_err" | grep -qi "workflows permission"; then
    open_or_comment_issue \
      "ARM64 自动同步需要配置 SYNC_TOKEN (${TARGET_TAG})" \
      "上游 \`${UPSTREAM_REPO}\` 的 \`${TARGET_TAG}\` 修改了 \`.github/workflows/*\`，默认的 \`GITHUB_TOKEN\` 没有 \`workflow\` 权限，因此无法直接推送到 \`${ARM64_BRANCH}\`。

任选以下方式之一即可完成同步：
1. **一次性配置（推荐，之后全自动）**：在 GitHub 生成一个带 \`repo\` + \`workflow\` 权限的 Classic PAT，添加到本仓库 Settings -> Secrets and variables -> Actions，命名为 \`SYNC_TOKEN\`，然后重跑 \`Sync Upstream (ARM64)\` workflow。
2. **本地一键同步**：
\`\`\`bash
cd ~/Projects/Bennu
./scripts/sync-upstream.sh
\`\`\`"
  fi
  exit 1
fi

git tag -a "${NEW_TAG}" -m "Bennu ${TARGET_TAG}-r${NEXT_REV}"
git push origin "refs/tags/${NEW_TAG}"

ARM64_COMMITS="$(git log --no-merges --oneline "${TARGET_TAG}..HEAD" | sed 's/^/- /')"
RELEASE_NOTES="> 基于 [${UPSTREAM_REPO} ${TARGET_TAG}](https://github.com/${UPSTREAM_REPO}/releases/tag/${TARGET_TAG}) 的 Linux 维护版本，以 **ARM64 (\`aarch64\`)** 为主力测试平台，同时提供 **\`x86_64\`** 预编译包（\`.tar.xz\` / \`.deb\`）。

### 维护与性能补丁（相对上游 ${TARGET_TAG}）
${ARM64_COMMITS:-"- （无额外提交）"}"

if command -v gh >/dev/null 2>&1; then
  RELEASE_ARGS=(
    "${NEW_TAG}"
    -R "$FORK_REPO"
    --title "Bennu ${TARGET_TAG}-r${NEXT_REV}"
    --notes "$RELEASE_NOTES"
  )
  if [ "$IS_PRERELEASE" = "true" ]; then
    RELEASE_ARGS+=(--prerelease)
  fi
  gh release create "${RELEASE_ARGS[@]}"
  echo "  ✔ 已发布 GitHub Release: https://github.com/${FORK_REPO}/releases/tag/${NEW_TAG}"
else
  echo "  ⚠️  未检测到 gh CLI，仅推送了标签 ${NEW_TAG}，请手动创建 Release。"
fi
