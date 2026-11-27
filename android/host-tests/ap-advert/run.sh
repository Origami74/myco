#!/usr/bin/env bash
# Compile the real ApRadio against small deterministic host fakes; no Gradle/SDK build.
set -euo pipefail
cd "$(dirname "$0")/../../.."
: "${JAVA_HOME:?Set JAVA_HOME to a JDK}"
cache="${GRADLE_USER_HOME:-$HOME/.gradle}/caches/modules-2/files-2.1"
shopt -s nullglob
jars=("$cache"/org.jetbrains.kotlin/kotlin-{compiler-embeddable,stdlib,script-runtime,reflect,daemon-embeddable}/*/*/*.jar
      "$cache"/org.jetbrains.kotlinx/kotlinx-coroutines-core-jvm/*/*/*.jar
      "$cache"/org.jetbrains/annotations/*/*/*.jar
      "$cache"/org.jetbrains.intellij.deps/trove4j/*/*/*.jar)
if ((${#jars[@]} == 0)); then
    printf 'No cached Kotlin compiler dependencies; refusing to download.\n' >&2
    exit 1
fi
classpath=$(IFS=:; printf '%s' "${jars[*]}")
output=$(mktemp -d)
trap 'rm -rf "$output"' EXIT
"$JAVA_HOME/bin/java" -Xmx256m -cp "$classpath" org.jetbrains.kotlin.cli.jvm.K2JVMCompiler \
    -no-stdlib -no-reflect -jvm-target 17 -classpath "$classpath" -d "$output" \
    android/app/src/main/java/app/myco/ap/ApRadio.kt \
    android/host-tests/ap-advert/*.kt
"$JAVA_HOME/bin/java" -Xmx128m -cp "$output:$classpath" app.myco.ap.ApAdvertLifecycleTestKt "$@"
