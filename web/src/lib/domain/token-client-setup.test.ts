import { describe, expect, it } from 'vitest';
import {
	buildClientSetupGuide,
	buildClientSetupMarkdown,
	CLIENT_SETUP_OPTIONS,
	mcpEndpointUrl,
	normalizeBaseUrl,
	type ClientSetupId
} from './token-client-setup.js';

describe('token-client-setup', () => {
	it('normalizes base URLs and builds the /mcp endpoint', () => {
		expect(normalizeBaseUrl('https://lab.example.com///')).toBe('https://lab.example.com');
		expect(normalizeBaseUrl('   ')).toBe('https://testlab.example.com');
		expect(mcpEndpointUrl('https://lab.example.com/')).toBe('https://lab.example.com/mcp');
	});

	it('produces valid JSON in Claude Code, Cursor, and labctl stdio recipes', () => {
		const ctx = { baseUrl: 'https://lab.internal:8443/', machinePrefix: 'e2e-' };
		const ids: ClientSetupId[] = ['claude-code', 'cursor', 'codex', 'labctl'];

		for (const id of ids) {
			const guide = buildClientSetupGuide(id, ctx);
			expect(guide.snippets.length).toBeGreaterThan(0);
			for (const snippet of guide.snippets) {
				if (snippet.language === 'json') {
					const parsed = JSON.parse(snippet.code) as { mcpServers?: { testlab?: unknown } };
					expect(parsed.mcpServers?.testlab).toBeDefined();
				}
			}
		}
	});

	it('wires machinePrefix into labctl mcp --prefix args', () => {
		const withPrefix = buildClientSetupGuide('labctl', {
			baseUrl: 'https://lab.example.com',
			machinePrefix: 'ai-'
		});
		const stdio = withPrefix.snippets.find((s) => s.id === 'labctl-mcp-stdio');
		expect(stdio).toBeDefined();
		const parsed = JSON.parse(stdio!.code) as {
			mcpServers: { testlab: { command: string; args: string[] } };
		};
		expect(parsed.mcpServers.testlab).toEqual({
			command: 'labctl',
			args: ['mcp', '--url', 'https://lab.example.com', '--prefix', 'ai-']
		});

		const withoutPrefix = buildClientSetupGuide('labctl', {
			baseUrl: 'https://lab.example.com',
			machinePrefix: null
		});
		const stdioNoPrefix = withoutPrefix.snippets.find((s) => s.id === 'labctl-mcp-stdio');
		const parsedNoPrefix = JSON.parse(stdioNoPrefix!.code) as {
			mcpServers: { testlab: { args: string[] } };
		};
		expect(parsedNoPrefix.mcpServers.testlab.args).toEqual([
			'mcp',
			'--url',
			'https://lab.example.com'
		]);
	});

	it('builds Claude Code headersHelper setup without embedding raw secrets', () => {
		const guide = buildClientSetupGuide('claude-code', {
			baseUrl: 'https://lab.example.com'
		});
		const script = guide.snippets.find((s) => s.id === 'claude-headers');
		const mcp = guide.snippets.find((s) => s.id === 'claude-mcp-json');
		expect(script?.code).toContain('mcp-headers.sh');
		expect(script?.code).toContain('chmod 600 ~/.config/testlab/mcp-token.env');
		expect(mcp?.code).toContain('"type": "http"');
		expect(mcp?.code).toContain('"url": "https://lab.example.com/mcp"');
		expect(mcp?.code).toContain('"headersHelper": "~/.config/testlab/mcp-headers.sh"');
	});

	it('builds Codex config.toml with bearer_token_env_var', () => {
		const guide = buildClientSetupGuide('codex', { baseUrl: 'https://lab.example.com' });
		const toml = guide.snippets.find((s) => s.id === 'codex-toml');
		expect(toml?.code).toContain('[mcp_servers.testlab]');
		expect(toml?.code).toContain('url = "https://lab.example.com/mcp"');
		expect(toml?.code).toContain('bearer_token_env_var = "TESTLAB_TOKEN"');
	});

	it('builds a Markdown guide scoped to granted scopes and prefix with real MCP tool names', () => {
		const md = buildClientSetupMarkdown('claude-code', {
			baseUrl: 'https://lab.example.com',
			tokenName: 'ci-runner',
			scopes: ['lab:read', 'lab:guest'],
			machinePrefix: 'ci-'
		});

		expect(md).toContain('# Testlab MCP & CLI setup (Claude Code)');
		expect(md).toContain('`POST https://lab.example.com/mcp`');
		expect(md).toContain('**Token label:** ci-runner');
		expect(md).toContain('`lab:read`, `lab:guest`');
		expect(md).toContain('`ci-`');
		expect(md).toContain('`guest_exec`');
		expect(md).toContain('`list_machines`');
		expect(md).not.toContain('`install_pack`');
		expect(md).toContain('$TESTLAB_TOKEN');
	});

	it('exposes every client option cleanly', () => {
		expect(CLIENT_SETUP_OPTIONS.map((o) => o.value)).toEqual([
			'claude-code',
			'cursor',
			'codex',
			'labctl'
		]);
		for (const opt of CLIENT_SETUP_OPTIONS) {
			const md = buildClientSetupMarkdown(opt.value, { baseUrl: 'https://lab.example.com' });
			expect(md).toContain(opt.label);
			expect(md).not.toMatch(/cloudflare|cf[_-]access/i);
		}
	});
});
