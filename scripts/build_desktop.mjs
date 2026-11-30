import { existsSync } from 'node:fs';
import { spawnSync } from 'node:child_process';
const candidates = process.env.FSS_PYTHON ? [process.env.FSS_PYTHON] : [...['.venv-reader-portable', '.venv-reader'].map(dir => process.platform === 'win32' ? `${dir}/Scripts/python.exe` : `${dir}/bin/python`).filter(existsSync), 'python3.14', 'python3.13', 'python3.12', 'python3', 'python'];
const python = candidates.find(command => spawnSync(command, ['-c', 'import sys; sys.exit(sys.version_info < (3, 12))']).status === 0);
if (!python) throw new Error('Building Foxy Scout requires Python 3.12+. Set FSS_PYTHON to its executable. Installed apps include the reader and do not need Python.');
const result = spawnSync(python, ['scripts/build_reader.py'], { stdio: 'inherit' });
process.exit(result.status ?? 1);
