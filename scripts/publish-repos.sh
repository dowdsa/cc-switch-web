#!/usr/bin/env bash
# 把本地 web 分支的当前树发布为 Gitee / GitHub 上的快照提交。
# - Gitee 分支 web：快照链（每个提交的父提交是上一个 Gitee 快照），推送是普通快进，不需要 --force。
# - GitHub 分支 main：无父单提交快照（需要 --force），保持原有行为，可用 --gitee-only 跳过。
# 两个仓库都不含上游历史；本地仍保留完整历史用于同步上游。
#
# 用法:
#   bash scripts/publish-repos.sh                 # 交互确认，Gitee + GitHub
#   bash scripts/publish-repos.sh --yes           # 非交互，Gitee + GitHub
#   bash scripts/publish-repos.sh --yes --gitee-only   # 只发 Gitee
set -euo pipefail

cd "$(dirname "${BASH_SOURCE[0]}")/.."

YES=0
GITEE_ONLY=0
for arg in "$@"; do
  case "$arg" in
    --yes) YES=1 ;;
    --gitee-only) GITEE_ONLY=1 ;;
    -h|--help) sed -n '2,13p' "$0"; exit 0 ;;
    *) echo "未知参数: $arg" >&2; exit 1 ;;
  esac
done

info() { printf '\033[1;34m[publish]\033[0m %s\n' "$*"; }
fail() { printf '\033[1;31m[publish]\033[0m %s\n' "$*" >&2; exit 1; }

[ -n "$(git status --porcelain --untracked-files=no)" ] && fail "工作区有未提交改动，请先提交。"
[ "$(git branch --show-current)" = "web" ] || fail "请先切换到 web 分支。"

GITEE_REMOTE="${GITEE_REMOTE:-origin}"
GITHUB_REMOTE="${GITHUB_REMOTE:-github}"
GITEE_LOCAL_BRANCH="${GITEE_LOCAL_BRANCH:-gitee}"
BASE_TAG="$(git describe --tags --abbrev=0 2>/dev/null || echo unknown)"
MESSAGE="CC Switch Web snapshot (based on upstream ${BASE_TAG})"
TREE="$(git rev-parse "web^{tree}")"

info "web@$(git rev-parse --short HEAD) → 快照：$MESSAGE"
info "Gitee: $GITEE_REMOTE/web（快照链，快进推送）"
[ "$GITEE_ONLY" -eq 0 ] && info "GitHub: $GITHUB_REMOTE/main（无父快照，需要 --force）"

if [ "$YES" -ne 1 ]; then
  read -r -p "继续？[y/N] " answer
  case "$answer" in
    y|Y|yes|YES) ;;
    *) echo "已取消"; exit 1 ;;
  esac
fi

# 上游 CI / Dependabot / 维护配置不适用于 Web 仓库，即使上游合并后重新出现也从快照中过滤。
FILTER_PATHS=(
  .github/workflows
  .github/actions
  .github/dependabot.yml
  .github/labeler.yml
  .github/CODEOWNERS
  .github/FUNDING.yml
)
INDEX_FILE="$(mktemp)"
GIT_INDEX_FILE="$INDEX_FILE" git read-tree "$TREE"
GIT_INDEX_FILE="$INDEX_FILE" git rm -r --cached --ignore-unmatch "${FILTER_PATHS[@]}" >/dev/null 2>&1 || true
SNAPSHOT_TREE="$(GIT_INDEX_FILE="$INDEX_FILE" git write-tree)"
rm -f "$INDEX_FILE"

# ---------- Gitee：快照链 ----------
# 链的上一环是本地 gitee 分支；它必须与远端 origin/web 一致，否则快进会失败（先 fetch）。
info "同步 Gitee 远端引用"
git fetch --quiet "$GITEE_REMOTE" refs/heads/web:refs/remotes/"$GITEE_REMOTE"/web || fail "无法读取 $GITEE_REMOTE/web"
REMOTE_TIP="$(git rev-parse "refs/remotes/$GITEE_REMOTE/web")"

if git show-ref --verify --quiet "refs/heads/$GITEE_LOCAL_BRANCH"; then
  LOCAL_TIP="$(git rev-parse "refs/heads/$GITEE_LOCAL_BRANCH")"
else
  LOCAL_TIP=""
fi

if [ -z "$LOCAL_TIP" ]; then
  # 首次切换到链式：以远端快照为链的起点。
  git branch "$GITEE_LOCAL_BRANCH" "$REMOTE_TIP" >/dev/null
  LOCAL_TIP="$REMOTE_TIP"
elif [ "$LOCAL_TIP" != "$REMOTE_TIP" ]; then
  if git merge-base --is-ancestor "$LOCAL_TIP" "$REMOTE_TIP"; then
    git branch -f "$GITEE_LOCAL_BRANCH" "$REMOTE_TIP" >/dev/null
    LOCAL_TIP="$REMOTE_TIP"
  else
    fail "本地 $GITEE_LOCAL_BRANCH ($(git rev-parse --short "$LOCAL_TIP")) 与 $GITEE_REMOTE/web ($(git rev-parse --short "$REMOTE_TIP")) 已分叉，请先人工确认"
  fi
fi

if [ "$(git rev-parse "$LOCAL_TIP^{tree}")" = "$SNAPSHOT_TREE" ]; then
  info "Gitee 已是最新树，跳过（$LOCAL_TIP）"
  GITEE_COMMIT="$LOCAL_TIP"
else
  GITEE_COMMIT="$(git commit-tree "$SNAPSHOT_TREE" -p "$LOCAL_TIP" -m "$MESSAGE")"
  git branch -f "$GITEE_LOCAL_BRANCH" "$GITEE_COMMIT" >/dev/null
  git push "$GITEE_REMOTE" "$GITEE_LOCAL_BRANCH:refs/heads/web"
  info "Gitee 已发布 $GITEE_COMMIT（快进）"
fi

# ---------- GitHub：无父快照（保持原行为） ----------
if [ "$GITEE_ONLY" -eq 0 ] && git remote get-url "$GITHUB_REMOTE" >/dev/null 2>&1; then
  if command -v gh >/dev/null 2>&1 && gh auth status --hostname github.com >/dev/null 2>&1; then
    info "推送到 GitHub ($GITHUB_REMOTE/main)"
    GH_COMMIT="$(git commit-tree "$SNAPSHOT_TREE" -m "$MESSAGE")"
    git branch -f publish "$GH_COMMIT" >/dev/null
    git -c credential.helper='!gh auth git-credential' push --force "$GITHUB_REMOTE" "$GH_COMMIT:refs/heads/main"
  else
    info "跳过 GitHub：未安装 gh 或未登录（gh auth login）"
  fi
elif [ "$GITEE_ONLY" -eq 1 ]; then
  info "按要求仅发布 Gitee，跳过 GitHub"
fi

info "发布完成"
info "  Gitee web = $GITEE_COMMIT"
info "本地完整历史仍在 web 分支；Gitee 快照链在本地 $GITEE_LOCAL_BRANCH 分支。"