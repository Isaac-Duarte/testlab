// Pure builders for MCP client and labctl CLI setup recipes on /tokens.
// Intentionally never accepts or embeds raw API token secrets.
import type { TokenScope } from '#lib/api/types/TokenScope.js';
import { shellQuote } from './machine-agent-brief.js';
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
const EXPORT_ENV_CMD = 'export TESTLAB_TOKEN="lab_<prefix>_<secret>"';
const CLAUDE_HEADERS_SCRIPT = [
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

const SCOPE_TOOLS: Record<TokenScope, string> = {
	'lab:read':
		'`list_machines`, `get_machine`, `list_nodes`, `host_capacity`, `list_catalog`, `list_images`, `list_snapshots`, `get_thermal_sensors`, `get_battery_presets`, `get_battery`, `list_wifi_adapters`, `get_wifi`, `list_packs`, `list_runbooks`',
	'lab:vm':
		'`create_machine`, `start_machine`, `stop_machine`, `hibernate_machine`, `restart_machine`, `resize_machine`, `clone_machine`, `create_snapshot`, `revert_snapshot`, `set_network_condition`, `set_thermal_sensors`, `update_thermal_sensor`, `set_battery`, `update_battery`, `attach_wifi`, `detach_wifi`, `delete_machine`',
	'lab:packs':
		'`install_pack`, `uninstall_pack`, `check_pack_health`, `collect_pack_logs`, `run_pack_action`, `run_runbook`',
	'lab:guest':
		'`guest_wait`, `guest_exec`, `guest_screenshot`, `guest_ui_tree`, `guest_act`, `guest_mouse`, `guest_send_keys`, `guest_clipboard`, `guest_unlock`, `guest_push_file`, `guest_pull_file`'
};

export const normalizeBaseUrl = (raw: string): string =>
	raw.trim().replace(/\/+$/, '') || DEFAULT_BASE_URL;

export const mcpEndpointUrl = (baseUrl: string): string => `${normalizeBaseUrl(baseUrl)}/mcp`;

const mcpServerJson = (testlab: Record<string, unknown>) =>
	JSON.stringify({ mcpServers: { testlab } }, null, 2);

export function buildClientSetupGuide(
	clientId: ClientSetupId,
	ctx: TokenClientContext
): ClientSetupGuide {
	const baseUrl = normalizeBaseUrl(ctx.baseUrl);
	const mcpUrl = mcpEndpointUrl(baseUrl);
	const prefix = ctx.machinePrefix?.trim() || null;

	switch (clientId) {
		case 'claude-code':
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
						code: CLAUDE_HEADERS_SCRIPT
					},
					{
						id: 'claude-mcp-json',
						title: '.mcp.json',
						language: 'json',
						code: mcpServerJson({
							type: 'http',
							url: mcpUrl,
							headersHelper: '~/.config/testlab/mcp-headers.sh'
						})
					}
				],
				notes: [
					`Endpoint: POST ${mcpUrl}. Sends Authorization: Bearer only; cookies are rejected with 401.`
				]
			};
		case 'cursor':
			return {
				id: 'cursor',
				label: 'Cursor / MCP JSON',
				summary: 'Streamable HTTP MCP server entry for Cursor, VS Code, or generic HTTP clients.',
				snippets: [
					{
						id: 'cursor-mcp-json',
						title: 'MCP server config',
						language: 'json',
						code: mcpServerJson({
							url: mcpUrl,
							headers: { Authorization: 'Bearer ${env:TESTLAB_TOKEN}' }
						})
					},
					{ id: 'cursor-env', title: 'Shell environment', language: 'sh', code: EXPORT_ENV_CMD }
				],
				notes: [
					'Keep tokens in user-level config or environment variables rather than committed repository files.'
				]
			};
		case 'codex':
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
						code: `[mcp_servers.testlab]\nurl = ${JSON.stringify(mcpUrl)}\nbearer_token_env_var = "TESTLAB_TOKEN"`
					},
					{ id: 'codex-env', title: 'Shell environment', language: 'sh', code: EXPORT_ENV_CMD }
				],
				notes: [
					'Codex reads TESTLAB_TOKEN at startup so the secret stays out of config.toml.',
					'Using a stdio-only client? Use labctl mcp under labctl CLI.'
				]
			};
		case 'labctl': {
			const args = ['mcp', '--url', baseUrl, ...(prefix ? ['--prefix', prefix] : [])];
			return {
				id: 'labctl',
				label: 'labctl CLI',
				summary: 'Sign in once for CLI automation and local stdio MCP (labctl mcp).',
				snippets: [
					{
						id: 'labctl-login',
						title: 'Sign in and verify',
						language: 'sh',
						code: `labctl login ${shellQuote(baseUrl)}\nlabctl me`
					},
					{
						id: 'labctl-config',
						title: '~/.config/labctl/config.toml (mode 0600)',
						language: 'toml',
						code: `url = ${JSON.stringify(baseUrl)}\ntoken = "lab_<prefix>_<secret>"`
					},
					{
						id: 'labctl-mcp-stdio',
						title: 'Stdio MCP bridge (labctl mcp)',
						language: 'json',
						code: mcpServerJson({ command: 'labctl', args })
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

export function buildClientSetupMarkdown(clientId: ClientSetupId, ctx: TokenClientContext): string {
	const guide = buildClientSetupGuide(clientId, ctx);
	const baseUrl = normalizeBaseUrl(ctx.baseUrl);
	const mcpUrl = mcpEndpointUrl(baseUrl);
	const prefix = ctx.machinePrefix?.trim() || null;
	const scopes = ctx.scopes?.length ? ctx.scopes : null;
	const tokenName = ctx.tokenName?.trim() || null;
	const listedScopes: readonly TokenScope[] = scopes ?? TOKEN_SCOPES.map((s) => s.scope);

	return [
		`# Testlab MCP & CLI setup (${guide.label})`,
		'',
		guide.summary,
		'',
		'## Connection',
		'',
		`- **Server URL:** \`${baseUrl}\``,
		`- **Streamable HTTP MCP endpoint:** \`POST ${mcpUrl}\``,
		'- **Authentication:** `Authorization: Bearer <token>` (cookies return `401`). Store the secret in `$TESTLAB_TOKEN` or a mode `0600` file; do not commit raw tokens.',
		...(tokenName ? [`- **Token label:** ${tokenName}`] : []),
		...(scopes ? [`- **Granted scopes:** ${scopes.map((s) => `\`${s}\``).join(', ')}`] : []),
		...(prefix
			? [
					`- **Machine name prefix:** \`${prefix}\` (mutating and guest operations are server-restricted to machines starting with \`${prefix}\`)`
				]
			: []),
		'- **Token boundaries:** Bearer tokens cannot manage other tokens, reveal guest passwords, open browser consoles, or call human-only admin routes (`403`).',
		'',
		'## Setup',
		'',
		...guide.snippets.flatMap((s) => [
			`### ${s.title}`,
			'',
			`\`\`\`${s.language}`,
			s.code,
			'```',
			''
		]),
		...(guide.notes.length ? ['## Notes', '', ...guide.notes.map((n) => `- ${n}`), ''] : []),
		'## Available MCP tools by scope',
		'',
		...listedScopes.flatMap((scope) => {
			const meta = TOKEN_SCOPES.find((s) => s.scope === scope);
			return [
				`- **\`${scope}\`**${meta ? ` — ${meta.description}` : ''}`,
				`  - Key tools: ${SCOPE_TOOLS[scope]}`
			];
		}),
		'',
		'## Quick check',
		'',
		'```sh',
		`LABCTL_URL=${shellQuote(baseUrl)} LABCTL_TOKEN="$TESTLAB_TOKEN" labctl me`,
		`LABCTL_URL=${shellQuote(baseUrl)} LABCTL_TOKEN="$TESTLAB_TOKEN" labctl machines`,
		'```'
	].join('\n');
}
