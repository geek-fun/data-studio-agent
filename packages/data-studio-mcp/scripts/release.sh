#!/usr/bin/env bash
set -euo pipefail

cd "$(dirname "${BASH_SOURCE[0]}")/../../.."

manifest=packages/data-studio-mcp/package.json
descriptor=packages/data-studio-mcp/server.json
name=$(jq -er '.name' "$manifest")
mcp_name=$(jq -er '.mcpName' "$manifest")

npm_version() {
  npm view "$name@$VERSION" version gitHead mcpName --json --prefer-online \
    --fetch-retries=1 --fetch-retry-mintimeout=1000 --fetch-timeout=10000
}

plan_release() {
  local source publish_npm metadata tag tagged

  source=$(git rev-parse HEAD)
  publish_npm=true

  if metadata=$(npm_version); then
    source=$(jq -er --arg version "$VERSION" --arg mcp "$mcp_name" '
      select(.version == $version and .mcpName == $mcp)
      | .gitHead | strings | select(test("^[a-f0-9]{40}$"))
    ' <<< "$metadata")
    git merge-base --is-ancestor "$source" HEAD
    git show "$source:$manifest" | jq -e --arg name "$name" --arg version "$VERSION" --arg mcp "$mcp_name" '
      .name == $name and .version == $version and .mcpName == $mcp
    ' >/dev/null
    publish_npm=false
    echo "$name@$VERSION is already on npm, resuming from $source"
  elif ! jq -e '.error.code == "E404"' <<< "$metadata" >/dev/null; then
    exit 1
  fi

  tag="data-studio-mcp-v$VERSION"
  if tagged=$(git rev-parse --verify --quiet "refs/tags/${tag}^{commit}") && [[ "$tagged" != "$source" ]]; then
    echo "::error::$tag already points to a different commit"
    exit 1
  fi

  git show "$source:$descriptor" | jq -e --arg name "$name" --arg mcp "$mcp_name" --arg version "$VERSION" '
    def npm_package: .registryType == "npm" and .identifier == $name;
    if .name != $mcp or (any(.packages[]?; npm_package) | not) then
      error("server.json must match the MCP name and npm package in package.json")
    else
      .version = $version | (.packages[] | select(npm_package) | .version) = $version
    end
  ' > "$descriptor"
  printf 'source=%s\npublish_npm=%s\n' "$source" "$publish_npm" >> "$GITHUB_OUTPUT"
}

verify_npm() {
  local attempt metadata

  for attempt in {1..24}; do
    if metadata=$(npm_version); then
      if ! jq -e --arg version "$VERSION" --arg source "$RELEASE_SOURCE" --arg mcp "$mcp_name" '
        .version == $version and .gitHead == $source and .mcpName == $mcp
      ' <<< "$metadata" >/dev/null; then
        echo "::error::$name@$VERSION does not match the expected npm source and metadata"
        exit 1
      fi
      echo "$name@$VERSION is available from $RELEASE_SOURCE"
      exit 0
    fi
    jq -e '.error.code == "E404"' <<< "$metadata" >/dev/null
    if [[ "$attempt" -lt 24 ]]; then
      sleep 5
    fi
  done
  echo "::error::$name@$VERSION did not become visible on npm"
  exit 1
}

registry_contains_version() {
  local url=$1 response status
  response=$(curl --silent --show-error --retry 3 --max-time 15 --write-out '\n%{http_code}' "$url") || return 2
  status=${response##*$'\n'}
  case "$status" in
    404) return 1 ;;
    200)
      if jq -e --arg name "$name" --arg mcp "$mcp_name" --arg version "$VERSION" '
        .server | .name == $mcp and .version == $version
        and any(.packages[]?; .registryType == "npm" and .identifier == $name and .version == $version)
      ' <<< "${response%$'\n'*}" >/dev/null; then
        return 0
      fi
      echo "::error::The published MCP Registry entry has different package metadata" ;;
    *) echo "::error::MCP Registry lookup returned HTTP $status" ;;
  esac
  return 2
}

publish_registry() {
  local server_path version_path url publisher attempt architecture archive

  server_path=$(jq -nr --arg name "$mcp_name" '$name | @uri')
  version_path=$(jq -nr --arg version "$VERSION" '$version | @uri')
  url="https://registry.modelcontextprotocol.io/v0.1/servers/$server_path/versions/$version_path"

  publisher="$RUNNER_TEMP/mcp-publisher"
  for attempt in 1 2 3; do
    if registry_contains_version "$url"; then
      echo "$mcp_name@$VERSION is already registered"
      exit 0
    elif [[ "$?" != 1 ]]; then
      exit 1
    fi
    if [[ "$attempt" == 1 ]]; then
      architecture=$(uname -m | sed 's/x86_64/amd64/;s/aarch64/arm64/')
      archive="mcp-publisher_linux_${architecture}.tar.gz"
      curl --fail --silent --show-error --location --retry 3 \
        "https://github.com/modelcontextprotocol/registry/releases/latest/download/$archive" |
        tar -xz -C "$RUNNER_TEMP" mcp-publisher
      "$publisher" login github-oidc
    fi
    if "$publisher" publish "$descriptor"; then
      exit 0
    fi
    if [[ "$attempt" -lt 3 ]]; then
      sleep 10
    fi
  done
  registry_contains_version "$url"
}

case "${1:-}" in
  plan) plan_release ;;
  verify-npm) verify_npm ;;
  publish-registry) publish_registry ;;
  *)
    echo "Usage: $0 {plan|verify-npm|publish-registry}" >&2
    exit 2 ;;
esac
