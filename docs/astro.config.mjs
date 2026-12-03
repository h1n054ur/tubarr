// @ts-check
import { defineConfig } from 'astro/config';
import starlight from '@astrojs/starlight';

// The site is served at https://tubarr.com/ by a Cloudflare Worker (docs/wrangler.jsonc).
const owner = 'h1n054ur';
const repo = 'tubarr';

export default defineConfig({
	site: 'https://tubarr.com',
	integrations: [
		starlight({
			title: 'Tubarr',
			logo: {
				light: './src/assets/tubarr-logo-horizontal-light-notagline.svg',
				dark: './src/assets/tubarr-logo-horizontal-dark-notagline.svg',
				alt: 'Tubarr',
				replacesTitle: true,
			},
			components: { SiteTitle: './src/components/DocsSiteTitle.astro' },
			customCss: ['./src/styles/brand.css', './src/styles/starlight.css'],
			description: 'YouTube as a source for Sonarr and Radarr, played in Jellyfin without storing a thing.',
			social: [{ icon: 'github', label: 'GitHub', href: `https://github.com/${owner}/${repo}` }],
			sidebar: [
				{
					label: 'Getting started',
					collapsed: false,
					items: ['getting-started/install', 'getting-started/quick-start', 'getting-started/first-run'],
				},
				{
					label: 'Setup',
					collapsed: true,
					items: ['setup/configuration', 'setup/sonarr-and-radarr', 'setup/prowlarr', 'setup/jellyfin'],
				},
				{
					label: 'Using Tubarr',
					collapsed: true,
					items: ['using/mappings-and-matching', 'using/podcasts', 'using/pins-and-unmatched'],
				},
				{
					label: 'Operations',
					collapsed: true,
					items: ['operations/sizing', 'operations/monitoring', 'operations/where-to-run', 'operations/backups-and-upgrades', 'operations/troubleshooting'],
				},
				{
					label: 'Reference',
					collapsed: true,
					items: ['reference/admin-api'],
				},
				{
					label: 'About',
					collapsed: true,
					items: ['about/faq', 'about/privacy', 'about/terms'],
				},
			],
		}),
	],
});
