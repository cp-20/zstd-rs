#!/usr/bin/env bash

set -euo pipefail

cd "$(dirname "$0")/.."

silesia_url="https://sun.aei.polsl.pl/~sdeor/corpus/silesia.zip"
silesia_sha256="0626e25f45c0ffb5dc801f13b7c82a3b75743ba07e3a71835a41e3d9f63c77af"
corpus_dir="public/corpus"
eight_mib=8388608

tmp_dir="$(mktemp -d)"
trap 'rm -rf "${tmp_dir}"' EXIT

curl --fail --location --silent --show-error --retry 3 --retry-delay 5 \
  --output "${tmp_dir}/silesia.zip" "${silesia_url}"
echo "${silesia_sha256}  ${tmp_dir}/silesia.zip" | sha256sum --check -

unzip -q "${tmp_dir}/silesia.zip" \
  dickens xml ooffice nci mozilla samba -d "${tmp_dir}"

rm -rf "${corpus_dir}"
mkdir -p "${corpus_dir}"

cp "${tmp_dir}/dickens" "${corpus_dir}/dickens"
cp "${tmp_dir}/xml" "${corpus_dir}/xml"
cp "${tmp_dir}/ooffice" "${corpus_dir}/ooffice"
head -c "${eight_mib}" "${tmp_dir}/nci" > "${corpus_dir}/nci"
head -c "${eight_mib}" "${tmp_dir}/mozilla" > "${corpus_dir}/mozilla"
head -c "${eight_mib}" "${tmp_dir}/samba" > "${corpus_dir}/samba"

declare -A expected_sizes=(
  [dickens]=10192446
  [xml]=5345280
  [ooffice]=6152192
  [nci]=${eight_mib}
  [mozilla]=${eight_mib}
  [samba]=${eight_mib}
)

for name in dickens xml ooffice nci mozilla samba; do
  actual_size="$(stat -c %s "${corpus_dir}/${name}")"
  if [ "${actual_size}" != "${expected_sizes[${name}]}" ]; then
    echo "unexpected corpus size for ${name}: expected ${expected_sizes[${name}]}, got ${actual_size}" >&2
    exit 1
  fi
done

echo "corpus is ready at ${corpus_dir}"
