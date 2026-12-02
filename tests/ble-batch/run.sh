#!/usr/bin/env bash
# Host characterization of the actual BleRadio batch callback + result handler.
# Android framework and JNI boundaries are replaced, not the scan handling code.
set -euo pipefail
cd "$(dirname "$0")/../.."
out=$(mktemp -d)
trap 'rm -rf "$out"' EXIT
python=${PYTHON:-python3}
"$python" tests/ble-batch/extract.py "$out/ScanHarness.kt"
cache=${GRADLE_USER_HOME:-$HOME/.gradle}/caches/modules-2/files-2.1
jars() { printf '%s:' "$cache"/"$1"/"$2"/*/*.jar; }
stdlib=$(jars org.jetbrains.kotlin/kotlin-stdlib 2.2.0)
compiler="$(jars org.jetbrains.kotlin/kotlin-compiler-embeddable 2.2.0)$stdlib$(jars org.jetbrains.kotlin/kotlin-reflect 2.0.21)$(jars org.jetbrains.kotlin/kotlin-script-runtime 2.2.0)$(jars org.jetbrains/annotations 13.0)$(jars org.jetbrains.kotlinx/kotlinx-coroutines-core-jvm 1.8.0)"
cp="$stdlib$(jars junit/junit 4.13.2)$(jars org.hamcrest/hamcrest-core 1.3)$(jars org.jetbrains/annotations 13.0)"
java=${JAVA_HOME:+$JAVA_HOME/bin/}java
if [[ -n ${ANDROID_JAR:-} ]]; then
    "$java" -Xmx512m -cp "$compiler" org.jetbrains.kotlin.cli.jvm.K2JVMCompiler -no-stdlib -no-reflect \
        -classpath "$cp:$ANDROID_JAR" -d "$out/android-classes" \
        android/app/src/main/java/app/myco/core/NativeCore.kt \
        android/app/src/main/java/app/myco/ble/BleRadio.kt \
        android/app/src/main/java/app/myco/ble/ScanBatchDelivery.kt
    printf 'Compiled complete BleRadio + NativeCore against Android API jar.\n'
fi
sources=("$out/ScanHarness.kt" tests/ble-batch/ScanBatchTest.kt android/app/src/test/java/app/myco/ble/ScanBatchDeliveryTest.kt)
helper=android/app/src/main/java/app/myco/ble/ScanBatchDelivery.kt
if [[ -f $helper ]]; then sources+=("$helper"); fi
"$java" -Xmx512m -cp "$compiler" org.jetbrains.kotlin.cli.jvm.K2JVMCompiler -no-stdlib -no-reflect -classpath "$cp" -d "$out/classes" "${sources[@]}"
"$java" -cp "$out/classes:$cp" org.junit.runner.JUnitCore app.myco.ble.ScanBatchTest app.myco.ble.ScanBatchDeliveryTest
