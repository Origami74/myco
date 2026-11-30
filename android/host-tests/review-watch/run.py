#!/usr/bin/env python3
"""Bounded host regression: compile the verbatim Activity watcher with real AndroidX lifecycle.

Uses already cached project dependencies; no Gradle/Rust build or new dependencies.
The client and uptime clock are controlled seams. IO uses the virtual-time dispatcher.
"""
import argparse
import fcntl
import glob
import os
from pathlib import Path
import re
import shutil
import subprocess
import tempfile

parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument('--output', required=True, type=Path)
parser.add_argument('--source', type=Path, help='Alternate Activity source for isolated mutation checks')
parser.add_argument('--java', help='Java executable; defaults to JAVA_HOME/bin/java, then PATH')
parser.add_argument('--coroutines-test', type=Path, help='Existing coroutines-test-jvm 1.7.3 jar; otherwise use Gradle cache')
parser.add_argument('--gradle-home', type=Path,
                    default=Path(os.environ.get('GRADLE_USER_HOME', Path.home() / '.gradle')),
                    help='Existing Gradle user home (default: GRADLE_USER_HOME or ~/.gradle)')
parser.add_argument('--build-lock', type=Path,
                    default=Path(tempfile.gettempdir()) / 'myco-heavy-build.lock',
                    help='Shared heavy-build lock (default: tempdir/myco-heavy-build.lock)')
args = parser.parse_args()
root = Path(__file__).resolve().parents[3]
gradle_home = args.gradle_home.expanduser()
cache = gradle_home / 'caches/modules-2/files-2.1'
java_candidate = args.java or (str(Path(os.environ['JAVA_HOME']) / 'bin/java')
                               if os.environ.get('JAVA_HOME') else 'java')
java = shutil.which(os.path.expanduser(java_candidate))
if not java:
    parser.error('Java executable not found or not executable: ' + java_candidate +
                 '; provide --java, JAVA_HOME, or Java on PATH (JDK 17+ required)')

def cached_file(base, pattern):
    matches = sorted(path for path in glob.glob(str(base / pattern)) if Path(path).is_file())
    if not matches:
        raise SystemExit('Missing cached dependency: ' + str(base / pattern) +
                         '; provide an existing --gradle-home cache; nothing will be downloaded')
    return matches[0]

def jar(pattern):
    return cached_file(cache, pattern)

if args.coroutines_test:
    coroutines_test = args.coroutines_test.expanduser()
    if not coroutines_test.is_file():
        parser.error('Missing --coroutines-test jar: ' + str(coroutines_test))
    coroutines_test = str(coroutines_test)
else:
    pattern = 'org.jetbrains.kotlinx/kotlinx-coroutines-test-jvm/1.7.3/*/*.jar'
    if not glob.glob(str(cache / pattern)):
        parser.error('Missing cached coroutines-test-jvm 1.7.3 jar in ' + str(cache) +
                     '; provide --coroutines-test /path/to/kotlinx-coroutines-test-jvm-1.7.3.jar; '
                     'nothing will be downloaded')
    coroutines_test = jar(pattern)

source = (args.source or root / 'android/app/src/main/java/app/myco/NappletActivity.kt').read_text()
start = source.index('    private fun watchReview() {')
end = source.index('\n    /**', start)
method = source[start:end].replace('private fun watchReview()', 'fun watchReview()', 1)
constants = '\n'.join(re.findall(r'^\s*(?:private )?const val REVIEW_(?:POLL|APPEAR)_MS[^\n]*', source, re.M))
assert 'REVIEW_POLL_MS' in constants and 'REVIEW_APPEAR_MS' in constants
header = '''package app.myco
import androidx.lifecycle.*
import kotlinx.coroutines.*
import kotlinx.coroutines.test.*
object Dispatchers { lateinit var io: CoroutineDispatcher; val IO get() = io }
object SystemClock { lateinit var now: () -> Long; fun uptimeMillis() = now() }
class State(val nappletReview: String?)
class Client { @Volatile var slot: String? = null; @Volatile var reads = 0
    @Volatile var beforeReturn: (() -> Unit)? = null
    fun state(): State {
        reads++
        val snapshot = State(slot)
        beforeReturn?.invoke()
        return snapshot
    }
}
class ReviewWindow : LifecycleOwner {
    val registry = LifecycleRegistry.createUnsafe(this)
    override val lifecycle: Lifecycle get() = registry
    val client = Client()
    val publications = mutableListOf<String?>()
    var review: String? = null
        set(value) { field = value; publications.add(value) }
    var reviewWatch: Job? = null
'''
stdlib = jar('org.jetbrains.kotlin/kotlin-stdlib/2.2.0/*/*.jar')
annotations = jar('org.jetbrains/annotations/13.0/*/*.jar')
coroutines = jar('org.jetbrains.kotlinx/kotlinx-coroutines-core-jvm/1.8.0/*/*.jar')
compiler = [jar('org.jetbrains.kotlin/kotlin-compiler-embeddable/2.2.0/*/*.jar'), stdlib,
            jar('org.jetbrains.kotlin/kotlin-reflect/2.0.21/*/*.jar'),
            jar('org.jetbrains.kotlin/kotlin-script-runtime/2.2.0/*/*.jar'), annotations, coroutines]
cp = [stdlib, annotations, coroutines, jar('junit/junit/4.13.2/*/*.jar'),
      jar('org.hamcrest/hamcrest-core/1.3/*/*.jar'),
      jar('androidx.lifecycle/lifecycle-common-jvm/2.8.7/*/*.jar'),
      jar('androidx.arch.core/core-common/2.2.0/*/*.jar')]
for pattern in ['lifecycle-runtime-release', 'core-runtime-2.2.0']:
    cp.append(cached_file(gradle_home / 'caches',
                          f'*/transforms/*/transformed/{pattern}/jars/classes.jar'))
cp.append(coroutines_test)
args.output.mkdir(parents=True, exist_ok=True)
with args.build_lock.expanduser().open('a') as lock:
    fcntl.flock(lock, fcntl.LOCK_EX)
    mem = dict(re.findall(r'^(\w+):\s+(\d+)', Path('/proc/meminfo').read_text(), re.M))
    print('MemAvailable KiB:', mem['MemAvailable'], flush=True)
    if int(mem['MemAvailable']) < 350 * 1024:
        raise SystemExit('Unsafe memory headroom (<350 MiB); no compiler started')
    active = subprocess.check_output(['ps', '-eo', 'pid,comm,args'], text=True)
    for line in active.splitlines():
        fields = line.split(None, 2)
        if len(fields) > 1 and fields[1] in ('rustc', 'cargo', 'java', 'kotlinc'):
            raise SystemExit('Active heavy process; no compiler started: ' + line)
    generated = args.output / 'ReviewWindow.kt'
    generated.write_text(header + method + '\ncompanion object {\n' + constants + '\n}\n}\n')
    classes = args.output / 'classes'
    classes.mkdir(exist_ok=True)
    command = [java, '-Xms16m', '-Xmx128m', '-XX:ReservedCodeCacheSize=32m',
               '-cp', ':'.join(compiler), 'org.jetbrains.kotlin.cli.jvm.K2JVMCompiler',
               '-no-stdlib', '-no-reflect', '-classpath', ':'.join(cp), '-d', str(classes),
               str(generated), str(Path(__file__).with_name('ReviewWatchTest.kt'))]
    print('Compile:', ' '.join(command), flush=True)
    subprocess.run(command, check=True)
    command = [java, '-Xms8m', '-Xmx64m', '-cp', ':'.join([str(classes)] + cp),
               'org.junit.runner.JUnitCore', 'app.myco.ReviewWatchTest']
    print('Test:', ' '.join(command), flush=True)
    raise SystemExit(subprocess.run(command).returncode)
