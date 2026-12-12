// Testlab docs (Astro Starlight). Built to dist/ and embedded in labd, which serves it under
// /docs/ (crates/labd/src/docs.rs). Everything is local: fonts are bundled, search is
// Pagefind's static index, and no page loads anything from the internet.
import starlight from '@astrojs/starlight';
import { defineConfig } from 'astro/config';
import scrollableTables from './src/scrollable-tables-plugin.mjs';

export default defineConfig({
	base: '/docs',
	trailingSlash: 'always',
	// No telemetry, no prefetching from other origins, no image service that needs sharp.
	image: { service: { entrypoint: 'astro/assets/services/noop' } },
	integrations: [
		scrollableTables(),
		starlight({
			title: 'Testlab',
			description:
				'Create and manage Windows, Linux, and macOS test machines across a distributed compute fleet.',
			favicon: '/favicon.svg',
			social: [
				{
					icon: 'github',
					label: 'GitHub',
					href: 'https://github.com/Isaac-Duarte/testlab'
				}
			],
			customCss: [
				'@fontsource-variable/inter',
				'@fontsource-variable/instrument-sans/wdth.css',
				'@fontsource-variable/jetbrains-mono',
				'./src/styles/testlab.css'
			],
			components: {
				ThemeProvider: './src/components/ThemeProvider.astro',
				SiteTitle: './src/components/SiteTitle.astro'
			},
			lastUpdated: false,
			pagination: true,
			credits: false,
			sidebar: [
				{ label: 'Start here', items: ['quick-start'] },
				{
					label: 'Machines',
					items: [
						'machines/create',
						'machines/console',
						'machines/snapshots',
						'machines/sharing',
						'machines/lifecycle',
						'machines/network',
						'machines/archive'
					]
				},
				{
					label: 'Images',
					items: ['images/catalog', 'images/register-iso', 'images/from-machine']
				},
				{
					label: 'Software packs & runbooks',
					items: ['packs/install', 'packs/profiles', 'packs/runbooks']
				},
				{
					label: 'Multi-node fleet',
					items: ['admin/nodes', 'admin/mac-nodes']
				},
				{
					label: 'Auth & security',
					items: ['admin/access']
				},
				{
					label: 'Storage & R2',
					items: ['admin/storage']
				},
				{
					label: 'Admin guide',
					items: [
						'admin/install',
						'admin/capacity',
						'admin/cleanup',
						'admin/backups',
						'admin/troubleshooting'
					]
				},
				{
					label: 'MCP & CLI',
					items: ['admin/labctl']
				},
				{ label: 'Reference', items: ['reference/labctl', 'reference/api'] }
			]
		})
	]
});
