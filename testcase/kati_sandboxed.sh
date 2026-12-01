#!/bin/bash
#
# Copyright 2026 Google Inc. All rights reserved
#
# Licensed under the Apache License, Version 2.0 (the "License");
# you may not use this file except in compliance with the License.
# You may obtain a copy of the License at
#
#      http://www.apache.org/licenses/LICENSE-2.0
#
# Unless required by applicable law or agreed to in writing, software
# distributed under the License is distributed on an "AS IS" BASIS,
# WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
# See the License for the specific language governing permissions and
# limitations under the License.

set -u

mk="$@"

if echo "${mk}" | grep -qv "kati"; then
  # Make doesn't support --emit_sandbox_disabled or .KATI_SANDBOXED.
  echo "Only sandboxed: sandbox_disabled NOT found"
  echo "Mixed: sandbox_disabled count=1"
else
  # 1. Only .KATI_SANDBOXED target
  cat <<EOF > Makefile
.KATI_SANDBOXED: sandboxed
sandboxed:
	echo sandboxed
EOF
  ${mk} --ninja --emit_sandbox_disabled > /dev/null
  if grep -q "sandbox_disabled = true" build.ninja; then
    echo "Only sandboxed: sandbox_disabled found"
  else
    echo "Only sandboxed: sandbox_disabled NOT found"
  fi

  # 2. Mixed sandboxed and unsandboxed targets
  cat <<EOF > Makefile
all: sandboxed_a sandboxed_b unsandboxed

.KATI_SANDBOXED: sandboxed_a
.KATI_SANDBOXED: sandboxed_b

sandboxed_a:
	echo sandboxed_a

sandboxed_b:
	echo sandboxed_b

unsandboxed:
	echo unsandboxed
EOF
  ${mk} --ninja --emit_sandbox_disabled > /dev/null
  count=$(grep -c "sandbox_disabled = true" build.ninja || true)
  echo "Mixed: sandbox_disabled count=${count}"
fi
