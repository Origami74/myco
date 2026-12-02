#!/usr/bin/env python3
"""Offline focused test of the checked-out BleService, without Gradle/Rust builds.
Requires populated Gradle and Robolectric caches. Artifacts live in a tempdir.
"""
import argparse
import os
from pathlib import Path
import subprocess
import tempfile
import zipfile

HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[2]
CACHE = Path(os.environ.get('GRADLE_USER_HOME', str(Path.home() / '.gradle'))) / 'caches/modules-2/files-2.1'
JAVA = Path(os.environ.get('JAVA_HOME', '/nix/store/ij5q131fzyqw8wh76y9nrj5jl45zviqw-openjdk-21.0.12+8')) / 'bin/java'
ANDROID = Path(os.environ.get('ANDROID_JAR', '/nix/store/lp7xi8wxyv6i6fdf1qbqc0pn743d9hnh-android-sdk-platforms-36/libexec/android-sdk/platforms/android-36/android.jar'))


def run(args):
    print('+', ' '.join('<classpath>' if i > 0 and str(args[i - 1]) in ('-cp', '-classpath') else str(arg) for i, arg in enumerate(args)), flush=True)
    result = subprocess.run(list(map(str, args)), cwd=ROOT)
    if result.returncode:
        raise SystemExit(result.returncode)


parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument('--service-ref', help='Compile BleService from this git revision without changing the worktree')
args = parser.parse_args()

with tempfile.TemporaryDirectory(prefix='myco-ble-test-') as tmp:
    tmp = Path(tmp)
    groups = ['androidx.*', 'org.robolectric', 'junit', 'org.hamcrest',
              'org.jetbrains', 'org.jetbrains.kotlinx', 'org.ow2.asm',
              'com.google.guava', 'com.google.errorprone', 'com.google.code.findbugs',
              'com.google.j2objc', 'javax.inject', 'javax.annotation',
              'org.conscrypt', 'com.almworks.sqlite4java', 'org.bouncycastle']
    jars = []
    for group in groups:
        jars.extend(CACHE.glob(group + '/*/*/*/*.jar'))
    for artifact in ['kotlin-stdlib', 'kotlin-reflect', 'kotlin-stdlib-jdk7', 'kotlin-stdlib-jdk8']:
        jars.extend(CACHE.glob('org.jetbrains.kotlin/' + artifact + '/*/*/*.jar'))
    for i, aar in enumerate(CACHE.glob('androidx.*/*/*/*/*.aar')):
        with zipfile.ZipFile(aar) as z:
            if 'classes.jar' in z.namelist():
                path = tmp / f'androidx-{i}.jar'
                path.write_bytes(z.read('classes.jar'))
                jars.append(path)
    cp = os.pathsep.join(map(str, jars))
    compiler = list(CACHE.glob('org.jetbrains.kotlin/kotlin-compiler-embeddable/2.2.0/*/*.jar'))
    compiler += list(CACHE.glob('org.jetbrains.kotlin/kotlin-script-runtime/*/*/*.jar'))
    compiler_cp = os.pathsep.join(map(str, compiler)) + os.pathsep + cp
    classes = tmp / 'classes'
    classes.mkdir()
    service_path = 'android/app/src/main/java/app/myco/ble/BleService.kt'
    service = ROOT / service_path
    if args.service_ref:
        source = subprocess.run(['git', 'show', args.service_ref + ':' + service_path], cwd=ROOT, capture_output=True, check=True).stdout
        service = tmp / 'BleService.kt'
        service.write_bytes(source)
        print('Testing BleService revision:', args.service_ref, flush=True)
    sources = [service, ROOT / 'android/app/src/main/java/app/myco/ble/BleRadio.kt',
               HERE / 'BleServiceInitializationTest.kt', *sorted((HERE / 'doubles').glob('*.kt'))]
    run([JAVA, '-Xmx512m', '-cp', compiler_cp, 'org.jetbrains.kotlin.cli.jvm.K2JVMCompiler',
         '-no-stdlib', '-no-reflect', '-jvm-target', '17', '-classpath', str(ANDROID) + os.pathsep + cp,
         '-d', classes, *sources])
    android_deps = tmp / 'android-deps'
    android_deps.mkdir()
    for jar in (Path.home() / '.m2/repository/org/robolectric/android-all-instrumented').glob('*/*.jar'):
        (android_deps / jar.name).symlink_to(jar)
    run([JAVA, '-Xmx512m', '-Drobolectric.offline=true',
         '-Drobolectric.dependency.dir=' + str(android_deps),
         '-cp', str(classes) + os.pathsep + str(ANDROID) + os.pathsep + cp,
         'org.junit.runner.JUnitCore', 'app.myco.ble.BleServiceInitializationTest'])
