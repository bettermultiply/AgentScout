import { createRequire } from 'node:module';
import { resolve } from 'node:path';
import { createInterface } from 'node:readline';
import { loadModelRuntime } from './model-runtime.ts';

const root = process.env.ASCOUT_PI_ROOT;
if (!root) throw Error('ASCOUT_PI_ROOT is required');
const args = process.argv.slice(2);
const checkModels = args.at(-1) === '--check-models';
if (checkModels) args.pop();
if (args.length && (args.length !== 2 || args[0] !== '--models' || !args[1])) {
    throw Error('usage: policy-provider.ts [--models <path>] [--check-models]');
}
const require = createRequire(resolve(root, 'package.json'));
const policyModelServicePath = resolve(root, 'packages/pi-integration/src/policy-model-service.ts');
let servePolicyModel;
try {
    ({ servePolicyModel } = require(policyModelServicePath));
} catch (error) {
    const reason = error instanceof Error ? `: ${error.message}` : '';
    throw Error(`Failed to load Pi policy model service at ${policyModelServicePath}${reason}`, {cause: error});
}
const { ModelRuntime } = require(resolve(root, 'packages/coding-agent/src/index.ts'));
try {
    const { runtime } = await loadModelRuntime(() => ModelRuntime.create({allowModelNetwork: false}), args[1]);
    if (checkModels) {
        const lines = createInterface({input: process.stdin, crlfDelay: Infinity});
        for await (const line of lines) {
            const models: string[] = JSON.parse(line);
            const configured = models.filter(id => {
                const separator = id.indexOf('/');
                return runtime.getModel(id.slice(0, separator), id.slice(separator + 1)) !== undefined;
            });
            process.stdout.write(JSON.stringify(configured) + '\n');
            break;
        }
    } else {
        await servePolicyModel(runtime);
    }
} catch {
    // Provider configuration and error messages may contain credentials.
    process.exitCode = 1;
}
