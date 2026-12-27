#!/usr/bin/env bash
# Sourced by the read-only plan and protected publish steps (set -euo pipefail).

image_digest() {
  local image=$1 result
  if result=$(docker buildx imagetools inspect "$image" --format '{{.Manifest.Digest}}' 2>&1); then
    [[ "$result" =~ ^sha256:[a-f0-9]{64}$ ]] || {
      echo "Invalid index digest for $image" >&2
      return 1
    }
    printf '%s\n' "$result"
    return
  fi
  # Only an explicit missing manifest counts. DNS, auth and other lookup errors
  # must never authorize pushing a tag, even if they end in "not found".
  result=${result#ERROR: }
  case "${result,,}" in
    "$image: not found"|"$image: manifest unknown"|"manifest unknown"|"manifest unknown: manifest unknown"|manifest_unknown)
      echo missing ;;
    *)
      echo "Cannot confirm availability of $image: $result" >&2
      return 1 ;;
  esac
}

image_revision() {
  local ref="${1%:*}@$2"
  docker buildx imagetools inspect "$ref" --raw |
    jq -e '[.manifests[].platform | select(.os == "linux") | .architecture] | sort == ["amd64","arm64"]' >/dev/null || {
      echo "Expected a linux/amd64 + linux/arm64 image index for $ref" >&2
      return 1
    }
  docker buildx imagetools inspect "$ref" --format '{{json .Image}}' |
    jq -er '[.["linux/amd64"], .["linux/arm64"]]
      | map(.config.Labels["org.opencontainers.image.revision"]) | unique
      | if length == 1 and (.[0] // "" | test("^[a-f0-9]{40}$")) then .[0]
        else error("Missing or inconsistent participant image revisions") end'
}

plan_image() {
  local image=$1 receipt released engine expected tag digest revision
  # The previous push may have stopped at require_tip before publishing anything.
  receipt=$(curl -fsSL --max-time 30 https://github.com/ProofMesh-org/ProofMesh/releases/latest/download/release.json)
  released=$(jq -er '.image' <<< "$receipt")
  engine=$(jq -er '.engine' <<< "$receipt")
  expected=$(jq -er '.digest' <<< "$receipt")
  if [[ ! "$engine" =~ ^[a-f0-9]{40}$ || ! "$expected" =~ ^sha256:[a-f0-9]{64}$ ]] ||
     ! git merge-base --is-ancestor "$engine" HEAD ||
     ! tag=$(git show "$engine:deploy/verifier/release-tag") ||
     [[ ! "$tag" =~ ^participant-v3\.[0-9]+\.[0-9]+$ || "$released" != "${image%:*}:$tag" ]]; then
    echo "Latest release receipt does not match the checked-out release history" >&2
    return 1
  fi

  digest=$(image_digest "$image")
  if [[ "$digest" == missing ]]; then
    if [[ "$image" == "$released" ]]; then
      echo "Published image $image is missing. Refusing to recreate an immutable tag." >&2
      return 1
    fi
    echo 'new_image=true'
    return
  fi

  revision=$(image_revision "$image" "$digest")
  if [[ "$image" == "$released" ]]; then
    [[ "$digest" == "$expected" ]] || {
      echo "Image digest differs from the last release receipt for $image" >&2
      return 1
    }
  else
    # A previous run may have pushed the image but stopped before the receipt.
    # Only reuse that build when the reviewed image inputs still match.
    if ! git merge-base --is-ancestor "$revision" HEAD ||
       ! git diff --quiet "$revision" HEAD -- deploy/verifier/{Dockerfile,participant-entrypoint.sh,release-tag} \
           tests/cross_repo/workbenches-v1.json ||
       [[ "$(git show "$revision:deploy/production/release.json" | jq -ceS '[.verifier,.goldbach_baseline]')" != \
          "$(jq -ceS '[.verifier,.goldbach_baseline]' deploy/production/release.json)" ]]; then
      echo "Existing $image came from different inputs. Review a new release tag." >&2
      return 1
    fi
  fi
  echo 'new_image=false'
  echo "image_digest=$digest"
}
