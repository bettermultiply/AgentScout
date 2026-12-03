import { accessSync, constants, existsSync, readFileSync, realpathSync, statSync } from 'node:fs';
import { createRequire } from 'node:module';
import { delimiter, dirname, join, resolve } from 'node:path';
import { pathToFileURL } from 'node:url';

function findDsh() {
    for (const dir of process.env.PATH?.split(delimiter) ?? []) {
        const executable = resolve(dir, 'dsh');
        try {
            accessSync(executable, constants.X_OK);
            if (statSync(executable).isFile()) return realpathSync(executable);
        } catch (error) {
            const code = (error as NodeJS.ErrnoException).code;
            if (code !== 'ENOENT' && code !== 'EACCES' && code !== 'ENOTDIR') throw error;
        }
    }
}

function installation() {
    const executable = findDsh();
    if (executable) {
        let dir = dirname(executable);
        while (true) {
            const manifest = join(dir, 'package.json');
            if (existsSync(manifest) && JSON.parse(readFileSync(manifest, 'utf8')).name === '@deepseek-ai/dsh') return dir;
            const parent = dirname(dir);
            if (parent === dir) throw Error(`Cannot locate the @deepseek-ai/dsh package behind ${executable}`);
            dir = parent;
        }
    }
    const local = process.env.ASCOUT_DSH_ROOT;
    if (!local) throw Error('dsh was not found on PATH. Install dsh or set ASCOUT_DSH_ROOT to its built checkout or package directory.');
    const checkout = resolve(local, 'apps/cli');
    return existsSync(join(checkout, 'package.json')) ? checkout : resolve(local);
}

// Resolve from dsh's own dependency graph so Cordis and its services share one instance.
export function dshModules() {
    const dir = installation();
    const anchor = join(dir, 'package.json');
    const profileBoot = join(dir, 'lib/profile-boot.js');
    if (!existsSync(profileBoot)) throw Error(`dsh profile boot is missing at ${profileBoot}. Build the dsh checkout or install a compatible dsh package.`);
    const modules = createRequire(anchor);
    return {
        resolve: (name: string) => modules.resolve(name),
        profileBoot: () => import(pathToFileURL(profileBoot).href),
        load: (name: string, dependencyOf?: string) => {
            const from = dependencyOf ? createRequire(modules.resolve(dependencyOf)) : modules;
            return import(pathToFileURL(from.resolve(name)).href);
        },
    };
}
