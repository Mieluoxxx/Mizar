#!/usr/bin/env bash
# Called only by the hosted Release workflow. The Mini never runs workflow steps.
set -euo pipefail
name="Mizar $TAG [mini:$GITHUB_RUN_ID]"
asset="mizar-$TAG-aarch64-apple-darwin.tar.gz"
existing=$(gh api "repos/$GITHUB_REPOSITORY/releases?per_page=20" | jq -r --arg tag "$TAG" '.[] | select(.tag_name == $tag) | .name')
if [[ -z $existing ]]; then
  flags=(--verify-tag --draft --title "$name" --generate-notes)
  if [[ $PRERELEASE == true ]]; then flags+=(--prerelease); fi
  gh release create "$TAG" "${flags[@]}"
elif [[ $existing != "$name" ]]; then
  echo 'A different release already exists for this tag.' >&2
  exit 1
fi
mkdir -p dist
for attempt in {1..90}; do
  metadata=$(gh api "repos/$GITHUB_REPOSITORY/releases?per_page=20" | jq -c --arg name "$name" --arg tag "$TAG" --arg asset "$asset" '
    .[] | select(.draft and .name == $name and .tag_name == $tag and .author.login == "github-actions[bot]")
    | .assets[] | select(.name == $asset and .state == "uploaded")')
  if [[ -n $metadata ]]; then
    id=$(jq -r .id <<<"$metadata")
    digest=$(jq -r .digest <<<"$metadata")
    [[ $digest =~ ^sha256:[a-f0-9]{64}$ ]]
    gh api -H 'Accept: application/octet-stream' "repos/$GITHUB_REPOSITORY/releases/assets/$id" > "dist/$asset"
    echo "${digest#sha256:}  dist/$asset" | sha256sum -c -
    exit 0
  fi
  sleep 20
done
echo 'Mini timed out. Check its logs or rerun Release manually on GitHub-hosted macOS.' >&2
exit 1
