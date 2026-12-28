import unittest
from pathlib import Path
from tempfile import TemporaryDirectory

from compare import TICKS, sample, summarize, workload


class ProbeTests(unittest.TestCase):
    def test_rejects_throttled_window_even_if_distance_matches(self):
        marks = {'grid': (2, ['781', '997', '1.75']), 'scroll': (5, []),
                 'done': (15, ['7200', '10', '1000'])}
        with self.assertRaisesRegex(RuntimeError, 'paused'):
            workload(marks)
        marks['done'] = (15, ['7194', '600', '30'])
        self.assertEqual(workload(marks)['update_hz'], 60)

    def test_only_steady_state_samples_count(self):
        rows = [(i / 10, i / 20, 20, 10, None) for i in range(30)]
        rows[0] = (0, 0, 200, 100, 50)
        self.assertEqual(summarize(rows, 0, 3), dict(cpu=50, rss=20, pss=10, drm=None))
        with self.assertRaisesRegex(RuntimeError, 'Incomplete'):
            summarize(rows[:12], 0, 3)

    def test_process_memory_and_distinct_drm_clients(self):
        with TemporaryDirectory() as directory:
            proc = Path(directory)
            (proc / 'stat').write_text('1 (a ) b) R ' + '0 ' * 10 + '3 7')
            (proc / 'smaps_rollup').write_text('Rss: 2048 kB\nPss: 512 kB\n')
            fds = proc / 'fdinfo'
            fds.mkdir()
            for fd, client in enumerate([1, 1, 2]):
                (fds / str(fd)).write_text(
                    f'drm-pdev: 0000:00:02.0\ndrm-client-id: {client}\n'
                    'drm-resident-system: 1024 KiB\ndrm-resident-local0: 2 MiB\n')
            self.assertEqual(sample(proc)[1:], (10 / TICKS, 2, 0.5, 6))
            (fds / '3').write_text('drm-client-id: 3\n')
            self.assertIsNone(sample(proc)[-1])
