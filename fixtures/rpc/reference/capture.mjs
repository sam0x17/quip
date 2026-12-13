// Run on loopback alone, in an isolated empty home with a read-only
// reference agent. Only record event shapes, never prompts or transcripts.
import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { once } from 'node:events';
import { mkdtemp, readFile, readdir, writeFile } from 'node:fs/promises';
import { createServer } from 'node:http';
import { networkInterfaces } from 'node:os';
import { join } from 'node:path';
import { createInterface } from 'node:readline';

const [pkg, ...selected] = process.argv.slice(2);
assert(Object.values(networkInterfaces()).flat().every(entry => entry.internal));
assert.deepEqual(await readdir(process.env.HOME), []);
const { version } = JSON.parse(await readFile(join(pkg, 'package.json')));
assert.equal(version, '1.8.0');

function shape(record) {
    const { type, command, success, assistantMessageEvent, message } = record;
    const keys = Object.keys(record).sort();
    return {
        type, keys, command, success,
        delta: assistantMessageEvent?.type,
        role: message?.role,
        dataKeys: record.data ? Object.keys(record.data).sort() : undefined,
    };
}

async function capture(scenario) {
    const home = await mkdtemp('/tmp/fixture-');
    const records = [];
    const pending = [];
    const server = createServer(async (request, response) => {
        assert.equal(request.url, '/v1/chat/completions');
        for await (const _ of request) { /* consume the synthetic prompt */ }
        response.writeHead(200, { 'Content-Type': 'text/event-stream' });
        response.flushHeaders();
        pending.push(response);
    });
    server.listen(0, '127.0.0.1');
    await once(server, 'listening');
    const provider = {
        baseUrl: 'http://127.0.0.1:' + server.address().port + '/v1',
        api: 'openai-completions', apiKey: 'fixture',
        models: [{ id: 'echo', contextWindow: 65536, maxTokens: 4096 }],
    };
    await writeFile(join(home, 'models.json'), JSON.stringify({providers: {fixture: provider}}));
    await writeFile(join(home, 'sample.txt'), 'fixture text\n');
    const oneShot = scenario === 'json';
    const args = [
        join(pkg, 'dist/cli.js'), '--agent-dir', home, '--no-session',
        '--no-extensions', '--no-skills', '--no-prompt-templates', '--no-context-files',
        '--offline', '--provider', 'fixture', '--model', 'echo', '--mode',
        ...(oneShot ? ['json', 'hello'] : ['rpc']),
    ];
    const child = spawn(process.execPath, args, {
        cwd: home, env: {...process.env, HOME: home}, stdio: ['pipe', 'pipe', 'inherit'],
    });
    const exit = once(child, 'exit');
    const lines = createInterface({input: child.stdout});
    lines.on('line', line => records.push(shape(JSON.parse(line))));
    const send = (type, extra = {}) => child.stdin.write(JSON.stringify({id: type, type, ...extra}) + '\n');
    const wait = async predicate => {
        const deadline = Date.now() + 12000;
        while (!predicate()) {
            if (child.exitCode != null || Date.now() > deadline) {
                throw new Error(scenario + ' stopped at ' + records.map(r => r.type).join(','));
            }
            await new Promise(resolve => setTimeout(resolve, 10));
        }
    };
    const responded = command => wait(() => records.some(r => r.command === command));
    const settled = count => wait(() => records.filter(r => r.type === 'agent_settled').length >= count);
    async function reply(tool = false) {
        await wait(() => pending.length);
        const response = pending.shift();
        const delta = tool
            ? {tool_calls: [{index: 0, id: 'read_1', type: 'function',
                function: {name: 'read', arguments: JSON.stringify({path: 'sample.txt'})}}]}
            : {content: 'hello'};
        for (const [data, reason] of [[{role: 'assistant', ...delta}, null], [{}, tool ? 'tool_calls' : 'stop']]) {
            const chunk = {id: 'fixture', object: 'chat.completion.chunk', model: 'echo',
                choices: [{index: 0, delta: data, finish_reason: reason}]};
            response.write('data: ' + JSON.stringify(chunk) + '\n\n');
        }
        response.end('data: [DONE]\n\n');
    }
    try {
        if (oneShot) {
            child.stdin.end();
            await reply();
        } else if (scenario === 'errors') {
            send('unknown_command');
            await responded('unknown_command');
            child.stdin.write('{\n');
            await wait(() => records.length >= 2);
        } else if (scenario === 'bash-stream') {
            send('bash', {command: 'printf hello'});
            await responded('bash');
        } else {
            send('prompt', {message: 'hello'});
            await wait(() => pending.length);
            if (scenario.startsWith('abort')) {
                pending.shift();
                send('abort');
                await responded('abort');
                await settled(1);
                if (scenario === 'abort-then-prompt') {
                    send('prompt', {message: 'again'});
                    await reply();
                    await settled(2);
                }
            } else {
                if (scenario === 'steer-followup') {
                    send('steer', {message: 'steer'});
                    await responded('steer');
                    send('follow_up', {message: 'later'});
                    await responded('follow_up');
                }
                if (scenario === 'tool-turn') await reply(true);
                await reply();
                if (scenario === 'steer-followup') {
                    await reply();
                    await reply();
                }
                await settled(1);
            }
        }
        if (!oneShot) child.stdin.end();
        const [code] = await exit;
        assert.equal(code, 0);
        return records;
    } finally {
        if (child.exitCode == null) child.kill('SIGKILL');
        server.closeAllConnections();
        server.close();
    }
}

const scenarios = {};
for (const name of selected.length ? selected : [
    'basic-prompt', 'tool-turn', 'steer-followup', 'abort', 'abort-then-prompt', 'bash-stream', 'errors', 'json',
]) {
    scenarios[name] = await capture(name);
}
console.log(JSON.stringify({version, scenarios}, null, 2));
