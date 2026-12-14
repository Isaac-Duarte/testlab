import adapter from '@sveltejs/adapter-static';
import { sveltekit } from '@sveltejs/kit/vite';
import { defineConfig } from 'vitest/config';

// `npm run dev` proxies /api to a local labd (dev_user mode). Override with LABD_URL,
// e.g. LABD_URL=http://127.0.0.1:7613 npm run dev
const labd = process.env.LABD_URL ?? 'http://127.0.0.1:7610';

// SPA: labd embeds `build/` and serves index.html for unknown routes.
export default defineConfig({
	plugins: [
		sveltekit({
			compilerOptions: {
				runes: ({ filename }) =>
					filename.split(/[/\\]/).includes('node_modules') ? undefined : true
			},
			adapter: adapter({ fallback: 'index.html', strict: false })
		})
	],
	server: {
		fs: { allow: ['..'] },
		proxy: { '/api': { target: labd, changeOrigin: false, ws: true } }
	},
	preview: {
		proxy: { '/api': { target: labd, changeOrigin: false, ws: true } }
	},
	test: {
		include: ['src/**/*.test.ts'],
		environment: 'node'
	}
});
