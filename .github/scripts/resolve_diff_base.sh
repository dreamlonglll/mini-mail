# 计算 CI 变更检查（空白检查等）的对账基线，写进 $GITHUB_OUTPUT 的 sha=。
# 需要完整历史（checkout 的 fetch-depth: 0）。输入均经环境变量传入：
#   EVENT_NAME / PR_BASE_SHA / PUSH_BEFORE_SHA / REF_NAME / REF_TYPE / DEFAULT_BRANCH
set -euo pipefail

if [ "$EVENT_NAME" = "pull_request" ]; then
  base="$PR_BASE_SHA"
elif [ "$REF_TYPE" = "tag" ]; then
  # 发版 tag：覆盖上一个 v* tag 之后的全部提交；首个 tag 从根提交算起。
  prev="$(git describe --tags --abbrev=0 --match 'v*' HEAD^ 2>/dev/null || true)"
  if [ -n "$prev" ]; then
    base="$(git rev-parse "$prev^{commit}")"
  else
    base="$(git rev-list --max-parents=0 HEAD)"
  fi
elif [ "$REF_NAME" != "$DEFAULT_BRANCH" ]; then
  base="$(git merge-base HEAD "origin/$DEFAULT_BRANCH")"
elif [ "$EVENT_NAME" = "push" ] && \
     [ -n "$PUSH_BEFORE_SHA" ] && \
     [ "$PUSH_BEFORE_SHA" != "0000000000000000000000000000000000000000" ]; then
  base="$PUSH_BEFORE_SHA"
elif git rev-parse --verify HEAD^ >/dev/null 2>&1; then
  base="$(git rev-parse HEAD^)"
else
  base="$(git rev-list --max-parents=0 HEAD)"
fi
git cat-file -e "$base^{commit}"
echo "sha=$base" >> "$GITHUB_OUTPUT"
