#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")"
JAVA_HOME=${JAVA_HOME:-/nix/store/ij5q131fzyqw8wh76y9nrj5jl45zviqw-openjdk-21.0.12+8}
cache=${GRADLE_USER_HOME:-$HOME/.gradle}/caches/modules-2/files-2.1
out=$(mktemp -d)
trap 'rm -rf "$out"' EXIT
runtime=("$cache"/androidx.lifecycle/lifecycle-runtime-android/2.8.7/*/*.aar)
(cd "$out" && "$JAVA_HOME/bin/jar" xf "${runtime[0]}" classes.jar)
jars=("$out/classes.jar" "$cache"/androidx.annotation/annotation-jvm/*/*/*.jar "$cache"/androidx.lifecycle/lifecycle-common-jvm/2.8.7/*/*.jar "$cache"/androidx.arch.core/core-common/2.2.0/*/*.jar "$cache"/org.jetbrains.kotlin/kotlin-stdlib/2.2.0/*/*.jar "$cache"/org.jetbrains.kotlinx/kotlinx-coroutines-core-jvm/1.8.0/*/*.jar)
cp=$(IFS=:; printf '%s' "${jars[*]}")
"$JAVA_HOME/bin/javac" -cp "$cp" -d "$out" LifecycleReplayProbe.java
"$JAVA_HOME/bin/java" -Xmx128m -cp "$out:$cp" LifecycleReplayProbe
