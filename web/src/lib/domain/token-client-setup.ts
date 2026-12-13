// Pure builders for MCP client and labctl CLI setup recipes on /tokens.
// Intentionally never accepts or embeds raw API token secrets: all snippets use
// env-var placeholders or headersHelper so secrets stay out of project configs and chat logs.
import type { TokenScope } from '#lib/api/types/TokenScope.js';
import { TOKEN_SCOPES } from './tokens.js';

export type ClientSetupId = 'claude-code' | 'cursor' | 'codex' | 'labctl';

export interface ClientSetupOption {
	value: ClientSetupId;
	label: string;
}

export const CLIENT_SETUP_OPTIONS: ClientSetupOption[] = [
	{ value: 'claude-code', label: 'Claude Code' },
	{ value: 'cursor', label: 'Cursor / MCP JSON' },
	{ value: 'codex', label: 'Codex CLI' },
	{ value: 'labctl', label: 'labctl CLI' }
];

export interface TokenClientContext {
	baseUrl: string;
	scopes?: readonly TokenScope[];
	machinePrefix?: string | null;
	tokenName?: string | null;
}

export interface ClientSetupSnippet {
	id: string;
	title: string;
	language: 'sh' | 'json' | 'toml';
	code: string;
}

export interface ClientSetupGuide {
	id: ClientSetupId;
	label: string;
	summary: string;
	snippets: ClientSetupSnippet[];
	notes: string[];
}

const DEFAULT_BASE_URL = 'https://testlab.example.com';

/** Strip trailing slashes and fall back to an example URL when empty. */
export function normalizeBaseUrl(raw: string): string {
	const trimmed = raw.trim().replace(/\/+$/, '');
	return trimmed || DEFAULT_BASE_URL;
}

/** Streamable HTTP MCP endpoint for a controller base URL. */
export function mcpEndpointUrl(baseUrl: string): string {
	return `${normalizeBaseUrl(baseUrl)}/mcp`;
}

function shellQuote(value: string): string {
	if (/^[A-Za-z0-9._:@/+=-]+$/.test(value)) return value;
	return `'${value.replace(/'/g, "'\\''")}'`;
}

function tomlString(value: string): string {
	return JSON.stringify(value);
}

/** Build structured setup snippets for a specific MCP or CLI client. */
export function buildClientSetupGuide(
	clientId: ClientSetupId,
	ctx: TokenClientContext
): ClientSetupGuide {
	const baseUrl = normalizeBaseUrl(ctx.baseUrl);
	const mcpUrl = mcpEndpointUrl(baseUrl);
	const prefix = ctx.machinePrefix?.trim() || null;

	switch (clientId) {
		case 'claude-code': {
			const headersScript = [
				'mkdir -p ~/.config/testlab && chmod 700 ~/.config/testlab',
				"printf 'TESTLAB_TOKEN=lab_<prefix>_<secret>\\n' > ~/.config/testlab/mcp-token.env",
				'chmod 600 ~/.config/testlab/mcp-token.env',
				'',
				"cat > ~/.config/testlab/mcp-headers.sh <<'EOF'",
				'#!/usr/bin/env bash',
				'set -euo pipefail',
				'source "$HOME/.config/testlab/mcp-token.env"',
				'printf \'{"Authorization":"Bearer %s"}\\n\' "$TESTLAB_TOKEN"',
				'EOF',
				'chmod 700 ~/.config/testlab/mcp-headers.sh'
			].join('\n');

			const mcpJson = JSON.stringify(
				{
					mcpServers: {
						testlab: {
							type: 'http',
							url: mcpUrl,
							headersHelper: '~/.config/testlab/mcp-headers.sh'
						}
					}
				},
				null,
				2
			);

			return {
				id: 'claude-code',
				label: 'Claude Code',
				summary:
					'Streamable HTTP MCP with headersHelper so the Bearer token never enters project .mcp.json files.',
				snippets: [
					{
						id: 'claude-headers',
						title: '~/.config/testlab/mcp-headers.sh',
						language: 'sh',
						code: headersScript
					},
					{
						id: 'claude-mcp-json',
						title: '.mcp.json',
						language: 'json',
						code: mcpJson
					}
				],
				notes: [
					`Endpoint: POST ${mcpUrl}. Sends Authorization: Bearer only; cookies are rejected with 401.`,
					'Behind Cloudflare Access? Add CF-Access-Client-Id and CF-Access-Client-Secret keys to mcp-headers.sh.'
				]
			};
		}

		case 'cursor': {
			const mcpJson = JSON.stringify(
				{
					mcpServers: {
						testlab: {
							url: mcpUrl,
							headers: {
								Authorization: 'Bearer ${env:TESTLAB_TOKEN}'
							}
						}
					}
				},
				null,
				2
			);

			return {
				id: 'cursor',
				label: 'Cursor / MCP JSON',
				summary: 'Streamable HTTP MCP server entry for Cursor, VS Code, or generic HTTP clients.',
				snippets: [
					{
						id: 'cursor-mcp-json',
						title: 'MCP server config',
						language: 'json',
						code: mcpJson
					},
					{
						id: 'cursor-env',
						title: 'Shell environment',
						language: 'sh',
						code: 'export TESTLAB_TOKEN="lab_<prefix>_<secret>"'
					}
				],
				notes: [
					'Keep tokens in user-level config or environment variables rather than committed repository files.',
					'Behind Cloudflare Access? Add CF-Access-Client-Id and CF-Access-Client-Secret headers.'
				]
			};
		}

		case 'codex': {
			const codexToml = [
				'[mcp_servers.testlab]',
				`url = ${tomlString(mcpUrl)}`,
				'bearer_token_env_var = "TESTLAB_TOKEN"'
			].join('\n');

			return {
				id: 'codex',
				label: 'Codex CLI',
				summary:
					'Remote Streamable HTTP MCP reading the Bearer token from an environment variable.',
				snippets: [
					{
						id: 'codex-toml',
						title: '~/.codex/config.toml',
						language: 'toml',
						code: codexToml
					},
					{
						id: 'codex-env',
						title: 'Shell environment',
						language: 'sh',
						code: 'export TESTLAB_TOKEN="lab_<prefix>_<secret>"'
					}
				],
				notes: [
					'Codex reads TESTLAB_TOKEN at startup so the secret stays out of config.toml.',
					'Behind Cloudflare Access or using a stdio-only client? Use labctl mcp under labctl CLI.'
				]
			};
		}

		case 'labctl': {
			const loginCmd = [`labctl login ${shellQuote(baseUrl)}`, 'labctl me'].join('\n');

			const configToml = [
				`url = ${tomlString(baseUrl)}`,
				'token = "lab_<prefix>_<secret>"',
				'# Optional, only behind Cloudflare Access:',
				'# cf_access_client_id = "<client-id>.access"',
				'# cf_access_client_secret = "<client-secret>"'
			].join('\n');

			const mcpArgs = ['mcp', '--url', baseUrl];
			if (prefix) {
				mcpArgs.push('--prefix', prefix);
			}
			const stdioJson = JSON.stringify(
				{
					mcpServers: {
						testlab: {
							command: 'labctl',
							args: mcpArgs
						}
					}
				},
				null,
				2
			);

			return {
				id: 'labctl',
				label: 'labctl CLI',
				summary: 'Sign in once for CLI automation and local stdio MCP (labctl mcp).',
				snippets: [
					{
						id: 'labctl-login',
						title: 'Sign in and verify',
						language: 'sh',
						code: loginCmd
					},
					{
						id: 'labctl-config',
						title: '~/.config/labctl/config.toml (mode 0600)',
						language: 'toml',
						code: configToml
					},
					{
						id: 'labctl-mcp-stdio',
						title: 'Stdio MCP bridge (labctl mcp)',
						language: 'json',
						code: stdioJson
					}
				],
				notes: [
					'Or export LABCTL_URL and LABCTL_TOKEN instead of writing config.toml.',
					'Bearer tokens receive 403 on human-only admin routes (node enrollment, pack authoring, ISO uploads, archive/restore).'
				]
			};
		}
	}
}

const SCOPE_TOOLS: Record<TokenScope, string> = {
	'lab:read':
		'`list_machines`, `get_machine`, `list_nodes`, `host_capacity`, `list_catalog`, `list_images`, `list_snapshots`, `list_packs`, `list_runbooks`',
	'lab:vm':
		'`create_machine`, `start_machine`, `stop_machine`, `hibernate_machine`, `restart_machine`, `resize_machine`, `clone_machine`, `create_snapshot`, `revert_snapshot`, `set_network_condition`, `delete_machine`',
	'lab:packs':
		'`install_pack`, `uninstall_pack`, `check_pack_health`, `collect_pack_logs`, `run_pack_action`, `run_runbook`',
	'lab:guest':
		'`guest_wait`, `guest_exec`, `guest_screenshot`, `guest_ui_tree`, `guest_act`, `guest_mouse`, `guest_send_keys`, `guest_clipboard`, `guest_unlock`, `guest_push_file`, `guest_pull_file`'
};

/**
 * Build a secret-free Markdown guide for connecting an AI agent or CLI client to Testlab.
 * Always uses placeholders (`$TESTLAB_TOKEN` / `lab_<prefix>_<secret>`) so secrets are never leaked.
 */
export function buildClientSetupMarkdown(clientId: ClientSetupId, ctx: TokenClientContext): string {
	const guide = buildClientSetupGuide(clientId, ctx);
	const baseUrl = normalizeBaseUrl(ctx.baseUrl);
	const mcpUrl = mcpEndpointUrl(baseUrl);
	const prefix = ctx.machinePrefix?.trim() || null;
	const scopes = ctx.scopes && ctx.scopes.length > 0 ? ctx.scopes : null;
	const tokenName = ctx.tokenName?.trim() || null;

	const lines: string[] = [
		`# Testlab MCP & CLI setup (${guide.label})`,
		'',
		guide.summary,
		'',
		'## Connection',
		'',
		`- **Server URL:** \`${baseUrl}\``,
		`- **Streamable HTTP MCP endpoint:** \`POST ${mcpUrl}\``,
		'- **Authentication:** `Authorization: Bearer <token>` (cookies return `401`). Store the secret in `$TESTLAB_TOKEN` or a mode `0600` file; do not commit raw tokens.'
	];

	if (tokenName) {
		lines.push(`- **Token label:** ${tokenName}`);
	}
	if (scopes) {
		lines.push(`- **Granted scopes:** ${scopes.map((s) => `\`${s}\``).join(', ')}`);
	}
	if (prefix) {
		lines.push(
			`- **Machine name prefix:** \`${prefix}\` (mutating and guest operations are server-restricted to machines starting with \`${prefix}\`)`
		);
	}

	lines.push(
		'- **Token boundaries:** Bearer tokens cannot manage other tokens, reveal guest passwords, open browser consoles, or call human-only admin routes (`403`).',
		'',
		'## Setup',
		''
	);

	for (const snippet of guide.snippets) {
		lines.push(`### ${snippet.title}`, '', `\`\`\`${snippet.language}`, snippet.code, '```', '');
	}

	if (guide.notes.length > 0) {
		lines.push('## Notes', '');
		for (const note of guide.notes) {
			lines.push(`- ${note}`);
		}
		lines.push('');
	}

	const listedScopes: readonly TokenScope[] = scopes ?? TOKEN_SCOPES.map((s) => s.scope);
	lines.push('## Available MCP tools by scope', '');
	for (const scope of listedScopes) {
		const meta = TOKEN_SCOPES.find((s) => s.scope === scope);
		lines.push(`- **\`${scope}\`**${meta ? ` — ${meta.description}` : ''}`);
		lines.push(`  - Key tools: ${SCOPE_TOOLS[scope]}`);
	}

	lines.push(
		'',
		'## Quick check',
		'',
		'```sh',
		`LABCTL_URL=${shellQuote(baseUrl)} LABCTL_TOKEN="$TESTLAB_TOKEN" labctl me`,
		`LABCTL_URL=${shellQuote(baseUrl)} LABCTL_TOKEN="$TESTLAB_TOKEN" labctl machines`,
		'```'
	);

	return lines.join('\n');
}
