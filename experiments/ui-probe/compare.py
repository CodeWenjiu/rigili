"""Offline Wayland grid probe for cpui-grid."""

from collections import defaultdict
import json
import os
from pathlib import Path
import re
from statistics import median
import subprocess
import threading
import time


OUT = Path(__file__).resolve().parents[2] / 'target/ui-probe'
BINARY = OUT / 'release' / 'cpui-grid'
TICKS = os.sysconf('SC_CLK_TCK')


def check_memory():
    available = int(re.search(r'MemAvailable:\s+(\d+)', Path('/proc/meminfo').read_text())[1])
    if available < 6 * 1024 * 1024:
        raise RuntimeError('Less than 6 GiB available; stopping the probe')


def sample(proc):
    stat = (proc / 'stat').read_text().rsplit(')', 1)[1].split()
    cpu = (int(stat[11]) + int(stat[12])) / TICKS
    mem = {k: int(v) / 1024 for k, v in re.findall(
        r'^(\w+):\s+(\d+) kB', (proc / 'smaps_rollup').read_text(), re.M)}
    resident = {}
    for fd in (proc / 'fdinfo').iterdir():
        try:
            data = fd.read_bytes()
        except FileNotFoundError:
            continue
        client = re.search(rb'drm-client-id:\s*(\d+)', data)
        if client:
            key = (tuple(re.findall(rb'drm-pdev:\s*(\S+)', data)), client[1])
            sizes = re.findall(rb'drm-resident-[^:]+:\s*(\d+)[ \t]*(KiB|MiB|bytes)?', data)
            if not sizes:
                return time.monotonic(), cpu, mem['Rss'], mem['Pss'], None
            resident[key] = sum(int(n) * {b'KiB': 1/1024, b'MiB': 1, b'bytes': 1/1048576,
                                         b'': 1/1048576}[unit] for n, unit in sizes)
    return time.monotonic(), cpu, mem['Rss'], mem['Pss'], sum(resident.values())


def summarize(samples, begin, end):
    rows = [row for row in samples if begin + 0.6 <= row[0] < end - 0.2]
    if len(rows) < 5 or rows[-1][0] - rows[0][0] < end - begin - 1.4:
        raise RuntimeError('Incomplete samples')
    cpu = (rows[-1][1] - rows[0][1]) / (rows[-1][0] - rows[0][0]) * 100
    return dict(cpu=round(cpu, 2), **{k: round(median(vals), 2) if None not in vals else None
                                      for k, vals in zip(('rss', 'pss', 'drm'), list(zip(*rows))[2:])})


def workload(marks):
    width, height, scale = map(float, marks['grid'][1])
    duration = marks['done'][0] - marks['scroll'][0]
    distance, updates, gap_ms = marks['done'][1]
    if int(gap_ms) >= 500:
        raise RuntimeError(f'Scroll update paused for {gap_ms} ms; keep the window visible')
    if not (7100 <= float(distance) <= 7201 and 9.9 <= duration <= 10.3 and width >= 720):
        raise RuntimeError(f'Unexpected grid workload: {marks}')
    return dict(window=[width, height, scale], distance=float(distance),
                update_hz=round(int(updates) / duration, 2), max_gap_ms=int(gap_ms))


def measure(trace):
    check_memory()
    env = os.environ.copy()
    for key in ('WAYLAND_DEBUG', 'CPUI_TRACE'):
        env.pop(key, None)
    if trace:
        env['WAYLAND_DEBUG'] = 'client'
    marks, samples, surfaces = {}, [], defaultdict(list)

    def consume(pipe):
        for line in pipe:
            now = time.monotonic()
            if line.startswith(b'PROBE '):
                _, key, *args = line.decode().split()
                marks[key] = (now, args)
            elif trace and (m := re.search(rb'wl_surface[#@](\d+)\.attach\(wl_buffer', line)):
                surfaces[m[1]].append(now)

    start = time.monotonic()
    with subprocess.Popen([BINARY, '--bench'], stderr=subprocess.PIPE,
                          stdout=subprocess.DEVNULL, env=env) as child:
        reader = threading.Thread(target=consume, args=(child.stderr,))
        reader.start()
        try:
            while child.poll() is None:
                check_memory()
                if time.monotonic() - start > 25:
                    raise RuntimeError(f'{BINARY.name} stalled')
                if not trace and 'empty' in marks and 'done' not in marks:
                    try:
                        samples.append(sample(Path('/proc') / str(child.pid)))
                    except (ProcessLookupError, FileNotFoundError, KeyError, IndexError):
                        if 'done' not in marks:
                            raise
                time.sleep(0.15)
        finally:
            if child.poll() is None:
                child.kill()
                child.wait()
            reader.join()
    if child.returncode or not {'empty', 'grid', 'scroll', 'done'} <= marks.keys():
        raise RuntimeError(f'{BINARY.name} failed: {marks}')
    empty, grid, scroll, done = (marks[k][0] for k in ('empty', 'grid', 'scroll', 'done'))
    result = dict(name=BINARY.name, **workload(marks))
    if trace:
        stamps = max(([t for t in ts if scroll + 1 <= t < scroll + 9] for ts in surfaces.values()),
                     key=len, default=[])
        if len(stamps) < 2:
            raise RuntimeError('Wayland surface buffer attachments not observed')
        gaps = sorted((b-a)*1000 for a, b in zip(stamps, stamps[1:]))
        result.update(attach_hz=len(stamps)/8, p95_ms=round(gaps[int(len(gaps)*0.95)], 2))
    else:
        result.update(empty=summarize(samples, empty, grid), grid=summarize(samples, grid, scroll),
                      scroll=summarize(samples, scroll, done))
    return result


def main():
    runs = [measure(trace=True)]
    print('probe', runs[0], flush=True)
    for _ in range(3):
        result = measure(trace=False)
        if result['window'] != runs[0]['window']:
            raise RuntimeError('Window size or scale mismatch')
        runs.append(result)
    rows = runs[1:]
    print(BINARY.name, 'scroll updates/s', median(r['update_hz'] for r in rows))
    for phase in ('empty', 'grid', 'scroll'):
        print(BINARY.name, phase, {k: median(vals) if None not in vals else None
                            for k in rows[0][phase] if (vals := [r[phase][k] for r in rows])})
    (OUT / 'results.json').write_text(json.dumps(runs, indent=2) + '\n')


if __name__ == '__main__':
    main()
