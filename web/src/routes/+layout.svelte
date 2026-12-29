<script lang="ts">
	import { count } from '#lib/format.ts';
	import '../app.css';
	import { goto } from '$app/navigation';
	import { page } from '$app/state';
	import { onMount } from 'svelte';
	import { api, setUnauthorizedHandler } from '#lib/api.ts';
	import { auth } from '#lib/auth.svelte.ts';
	import { live } from '#lib/live.svelte.ts';
	import ActionLayer from '#lib/ActionLayer.svelte';
	import { KINDS } from '#lib/schema.ts';

	let { children } = $props();
	let unreachable = $state<string | null>(null);
	let menuOpen = $state(false);
	let instance = $state<string | null>(null);

	onMount(async () => {
		setUnauthorizedHandler(() => auth.expire());
		try {
			await auth.refresh();
			instance = (await api.health()).instance ?? null;
		} catch (e) {
			unreachable = e instanceof Error ? e.message : String(e);
		}
	});

	// Load live data once allowed; otherwise stop it and go to the login page.
	$effect(() => {
		if (!auth.status) return;
		if (auth.status.setup) {
			if (page.url.pathname !== '/setup') goto('/setup', { replaceState: true });
			return;
		}
		const onLogin = page.url.pathname === '/login';
		if (auth.allowed) {
			live.start();
		} else {
			live.stop();
			if (!onLogin) {
				const next = page.url.pathname + page.url.search;
				goto(`/login?next=${encodeURIComponent(next)}`, { replaceState: true });
			}
		}
	});

	// Close the mobile menu on navigation.
	$effect(() => {
		void page.url.pathname;
		menuOpen = false;
	});

	async function signOut() {
		await api.logout();
		auth.expire();
	}

	/** Unhandled problems: not acknowledged, not in a downtime. */
	let problems = $derived(live.summary ? live.summary.services.unhandled + live.summary.hosts.unhandled : 0);
	let bare = $derived(page.url.pathname === '/login' || page.url.pathname === '/setup' || !auth.allowed);

	const NAV = [
		{
			title: 'General',
			items: [{ href: '/', label: 'Tactical Overview' }]
		},
		{
			title: 'Current Status',
			items: [
				{ href: '/hosts', label: 'Hosts' },
				{ href: '/services', label: 'Services' },
				{ href: '/problems', label: 'Problems' },
				{ href: '/hostgroups', label: 'Host Groups' },
				{ href: '/servicegroups', label: 'Service Groups' },
				{ href: '/alerts', label: 'Alerts' },
				{ href: '/notifications', label: 'Notifications' }
			]
		},
		{
			title: 'System',
			items: [
				{ href: '/downtimes', label: 'Downtimes' },
				{ href: '/nodes', label: 'Nodes' },
				{ href: '/process', label: 'Process Info' },
				{ href: '/scheduler', label: 'Scheduling Queue' }
			]
		}
	];

	let admin = $derived(auth.admin);

	const CONFIG_NAV = [
		...KINDS.map((k) => ({ href: `/config/${k.path}`, label: k.label })),
		{ href: '/discovery', label: 'Discovery' },
		{ href: '/config/files', label: 'Files' },
		{ href: '/secrets', label: 'Secrets' }
	];

	function active(href: string) {
		const path = page.url.pathname;
		return href === '/' ? path === '/' : path === href || path.startsWith(`${href}/`);
	}

	const CONNECTION = { connecting: 'Connecting', live: 'Live', offline: 'Reconnecting', paused: 'Paused' } as const;
</script>

<svelte:head>
	<title>{problems > 0 ? `(${count(problems)}) ` : ''}Watcher{instance ? ` · ${instance}` : ''}</title>
</svelte:head>

{#if unreachable}
	<div class="content"><p class="notice">API unreachable: {unreachable}</p></div>
{:else if bare}
	{#if auth.status}{@render children()}{/if}
{:else}
	<div class="shell" class:open={menuOpen}>
		<aside class="side">
			<a class="brand" href="/">Watcher{#if instance}<span class="instance">{instance}</span>{/if}</a>
			<nav aria-label="Main">
				{#each NAV as group (group.title)}
					<div class="group">{group.title}</div>
					{#each group.items as item (item.href)}
						<a href={item.href} class:active={active(item.href)} aria-current={active(item.href) ? 'page' : undefined}>
							{item.label}
							{#if item.href === '/problems' && problems > 0}<span class="badge">{count(problems)}</span>{/if}
						</a>
					{/each}
				{/each}
				{#if admin}
					<div class="group">Configuration</div>
					{#each CONFIG_NAV as item (item.href)}
						<a href={item.href} class:active={active(item.href)} aria-current={active(item.href) ? 'page' : undefined}>
							{item.label}
						</a>
					{/each}
				{/if}
				{#if auth.status?.required}
					<div class="group">Settings</div>
					<a href="/account" class:active={active('/account')}>Account</a>
					{#if admin}<a href="/users" class:active={active('/users')}>Users</a>{/if}
				{/if}
			</nav>
		</aside>
		<button class="scrim" type="button" aria-label="Close menu" onclick={() => (menuOpen = false)}></button>

		<div class="main">
			<header class="top">
				<button class="menu" type="button" aria-label="Menu" onclick={() => (menuOpen = !menuOpen)}>☰</button>
				{#if live.connection === 'paused'}
					<button class="btn" type="button" onclick={() => live.refresh()}>Refresh</button>
				{/if}
				<button
					class="conn"
					type="button"
					data-connection={live.connection}
					aria-pressed={live.connection === 'paused'}
					title={live.connection === 'paused' ? 'Resume updates' : 'Pause updates'}
					onclick={() => (live.connection === 'paused' ? live.resume() : live.pause())}
				>
					<span class="dot"></span>{CONNECTION[live.connection]}
				</button>
				{#if auth.status?.user}
					<span class="user">{auth.status.user.username}</span>
					<button class="btn" type="button" onclick={signOut}>Sign out</button>
				{/if}
			</header>
			{#if live.error && !live.loaded}
				<div class="content"><p class="notice">API unreachable: {live.error}</p></div>
			{:else}
				{@render children()}
			{/if}
		</div>
	</div>
	<ActionLayer />
{/if}

<style>
	.shell {
		display: grid;
		grid-template-columns: var(--sidebar) 1fr;
		min-height: 100vh;
	}

	.side {
		background: var(--side-bg);
		color: var(--side-text);
		padding: 0 0 16px;
		position: sticky;
		top: 0;
		height: 100vh;
		overflow-y: auto;
	}

	.brand {
		display: block;
		padding: 14px 16px;
		font-size: 16px;
		font-weight: 700;
		letter-spacing: 0.04em;
		color: #fff;
		text-decoration: none;
		border-bottom: 1px solid rgb(255 255 255 / 0.06);
	}

	.instance {
		display: block;
		font-size: 11px;
		font-weight: 500;
		letter-spacing: 0;
		color: var(--side-muted);
	}

	.group {
		padding: 14px 16px 4px;
		font-size: 11px;
		font-weight: 600;
		text-transform: uppercase;
		letter-spacing: 0.06em;
		color: var(--side-muted);
	}

	nav a {
		display: flex;
		align-items: center;
		justify-content: space-between;
		padding: 6px 16px;
		color: var(--side-text);
		text-decoration: none;
		border-left: 3px solid transparent;
	}

	nav a:hover {
		background: var(--side-active);
		text-decoration: none;
	}

	nav a.active {
		background: var(--side-active);
		border-left-color: var(--link);
		color: #fff;
	}

	.badge {
		background: var(--crit);
		color: #fff;
		border-radius: 9px;
		padding: 0 7px;
		font-size: 11px;
		font-weight: 700;
		line-height: 17px;
	}

	.main {
		min-width: 0;
	}

	.top {
		display: flex;
		align-items: center;
		justify-content: flex-end;
		gap: 12px;
		height: 44px;
		padding: 0 20px;
		background: var(--panel);
		border-bottom: 1px solid var(--line);
	}

	.menu {
		display: none;
		margin-right: auto;
		font-size: 18px;
		background: none;
		border: 0;
		color: var(--text);
		cursor: pointer;
	}

	.conn {
		display: inline-flex;
		align-items: center;
		gap: 6px;
		color: var(--muted);
		font: inherit;
		font-size: 12px;
		padding: 3px 8px;
		background: none;
		border: 1px solid transparent;
		border-radius: 3px;
		cursor: pointer;
	}

	.conn:hover {
		border-color: var(--line);
	}

	.conn[data-connection='paused'] {
		color: var(--text);
		font-weight: 600;
		border-color: var(--line);
	}

	.dot {
		width: 8px;
		height: 8px;
		border-radius: 50%;
		background: var(--pending);
	}

	[data-connection='live'] .dot {
		background: var(--ok);
	}

	[data-connection='offline'] .dot {
		background: var(--warn);
	}

	.user {
		font-weight: 600;
	}

	.scrim {
		display: none;
	}

	@media (max-width: 720px) {
		.shell {
			grid-template-columns: 1fr;
		}
		.side {
			position: fixed;
			z-index: 20;
			left: 0;
			width: var(--sidebar);
			transform: translateX(-100%);
			transition: transform 150ms ease;
		}
		.open .side {
			transform: none;
		}
		.open .scrim {
			display: block;
			position: fixed;
			inset: 0;
			z-index: 10;
			background: rgb(0 0 0 / 0.35);
			border: 0;
		}
		.menu {
			display: block;
		}
		.top {
			padding: 0 10px;
		}
	}

	@media (prefers-reduced-motion: reduce) {
		.side {
			transition: none;
		}
	}
</style>
