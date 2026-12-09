// Testlab docs (Astro Starlight). Built to dist/ and embedded in labd, which serves it under
// /docs/ (crates/labd/src/docs.rs). Everything is local: fonts are bundled, search is
// Pagefind's static index, and no page loads anything from the internet.
import starlight from '@astrojs/starlight';
import { defineConfig } from 'astro/config';

export default defineConfig({
	base: '/docs',
	trailingSlash: 'always',
	// No telemetry, no prefetching from other origins, no image service that needs sharp.
	image: { service: { entrypoint: 'astro/assets/services/noop' } },
	integrations: [
		starlight({
			title: 'Testlab docs',
			description: 'Create and use Windows and Linux test machines from the browser.',
			favicon: '/favicon.svg',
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
					label: 'ControlUp agent',
					items: ['agent/install', 'agent/profiles']
				},
				{
					label: 'Admin guide',
					items: [
						'admin/install',
						'admin/access',
						'admin/capacity',
						'admin/cleanup',
						'admin/storage',
						'admin/labctl',
						'admin/backups',
						'admin/troubleshooting'
					]
				},
				{ label: 'Reference', items: ['reference/labctl', 'reference/api'] }
			]
		})
	]
});
