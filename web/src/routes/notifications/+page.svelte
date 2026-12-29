<!-- The notification log of all hosts and services: who was told what, and whether it arrived. -->
<script lang="ts">
	import { count } from '#lib/format.ts';
	import { goto } from '$app/navigation';
	import { page } from '$app/state';
	import { untrack } from 'svelte';
	import { api, ApiError, type SentNotification } from '#lib/api.ts';
	import Combobox from '#lib/Combobox.svelte';
	import { live } from '#lib/live.svelte.ts';
	import NotificationTable from '#lib/NotificationTable.svelte';

	const PAGE = 100;
	/** The most entries the API returns. */
	const MAX = 10_000;
	const RESULTS = [
		['', 'All'],
		['failed', 'FAILED']
	] as const;
	const RANGES = [
		['1h', '1h'],
		['24h', '24h'],
		['7d', '7d'],
		['30d', '30d'],
		['', 'All']
	] as const;

	let params = $derived(page.url.searchParams);
	let filter = $derived({
		host: params.get('host') ?? '',
		service: params.get('service') ?? '',
		contact: params.get('contact') ?? '',
		result: params.get('result') ?? '',
		since: params.get('since') ?? '24h'
	});

	let notifications = $state<SentNotification[]>([]);
	let limit = $state(PAGE);
	let loading = $state(true);
	/** More (older) entries may exist. */
	let more = $state(false);
	let noHistory = $state(false);
	let failed = $state<string | null>(null);

	function set(key: string, value: string) {
		const next = new URLSearchParams(page.url.search);
		if (value === '' && key !== 'since') next.delete(key);
		else next.set(key, value);
		if (key === 'host') next.delete('service');
		limit = PAGE;
		goto(`?${next}`, { replace: true, reset: false });
	}

	// Refetch when the filters or the limit change, after reloads, and with
	// the clock unless paused: repeats and slow deliveries come without a
	// state change. "Older" raises the limit instead of asking for entries
	// before the last one, because one notification to several channels has
	// the same time on each entry, and the rest of them would be left out.
	$effect(() => {
		const [f, max] = [filter, limit];
		void live.reloads;
		if (live.connection !== 'paused') void live.now;
		let current = true;
		api
			.notifications({
				host: f.host,
				service: f.service,
				contact: f.contact,
				failed: f.result === 'failed',
				since: f.since,
				limit: max
			})
			.then(
				(list) => {
					if (!current) return;
					notifications = list;
					more = list.length === max && max < MAX;
					noHistory = false;
					failed = null;
					loading = false;
				},
				(e) => {
					if (!current) return;
					noHistory = e instanceof ApiError && e.noDatabase;
					failed = e instanceof Error ? e.message : String(e);
					loading = false;
				}
			);
		return () => (current = false);
	});

	let hosts = $state<string[]>([]);
	let configured = $state<string[]>([]);
	$effect(() => {
		void live.reloads;
		api.names().then(
			(n) => {
				hosts = n.hosts;
				configured = n.contacts;
			},
			() => {}
		);
	});
	// The log also has contacts that were renamed or removed since.
	let contacts = $derived([...new Set([...configured, ...notifications.map((n) => n.contact)])]);

	// The inputs filter once they name a host or contact, or are cleared.
	let hostInput = $state(untrack(() => filter.host));
	$effect(() => {
		hostInput = filter.host;
	});
	$effect(() => {
		const v = hostInput.trim();
		if (v !== filter.host && (v === '' || hosts.includes(v))) set('host', v);
	});
	let contactInput = $state(untrack(() => filter.contact));
	$effect(() => {
		contactInput = filter.contact;
	});
	$effect(() => {
		const v = contactInput.trim();
		if (v !== filter.contact && (v === '' || contacts.includes(v))) set('contact', v);
	});
</script>

<div class="content">
	<div class="page-head">
		<h1>Notifications{filter.service ? ` · ${filter.host}/${filter.service}` : filter.host ? ` · ${filter.host}` : ''}</h1>
	</div>

	<div class="filters">
		<label>
			Host
			<Combobox bind:value={hostInput} options={hosts} placeholder="All" label="Host" />
		</label>
		{#if filter.service}
			<label>
				Service
				<span class="tag">{filter.service} <button type="button" aria-label="Clear service" onclick={() => set('service', '')}>×</button></span>
			</label>
		{/if}
		<label>
			Contact
			<Combobox bind:value={contactInput} options={contacts} placeholder="All" label="Contact" />
		</label>
		<label>
			Result
			<select value={filter.result} onchange={(e) => set('result', e.currentTarget.value)}>
				{#each RESULTS as [v, l] (v)}<option value={v}>{l}</option>{/each}
			</select>
		</label>
		<span class="ranges" role="group" aria-label="Time range">
			{#each RANGES as [v, l] (v)}
				<button type="button" aria-pressed={filter.since === v} onclick={() => set('since', v)}>{l}</button>
			{/each}
		</span>
	</div>

	{#if noHistory}
		<p class="notice">No database configured.</p>
	{:else if failed}
		<p class="notice error">{failed}</p>
	{:else if loading}
		<p class="notice">Loading…</p>
	{:else}
		<section class="panel">
			<div class="panel-title">Notification Log <span class="muted">{count(notifications.length)}{more ? '+' : ''}</span></div>
			<NotificationTable {notifications} showHost showService />
			{#if more}
				<div class="older"><button type="button" class="btn small" onclick={() => (limit = Math.min(limit + PAGE, MAX))}>Older</button></div>
			{/if}
		</section>
	{/if}
</div>

<style>
	.filters {
		display: flex;
		flex-wrap: wrap;
		align-items: end;
		gap: 8px 14px;
		margin-bottom: 12px;
		font-size: 12px;
	}

	.filters label {
		display: flex;
		flex-direction: column;
		gap: 2px;
		color: var(--muted);
		font-weight: 600;
	}

	.filters select {
		font: inherit;
		font-weight: 400;
		color: var(--text);
		background: var(--panel);
		border: 1px solid var(--line);
		border-radius: 3px;
		padding: 3px 6px;
	}

	.filters .tag {
		color: var(--text);
		font-weight: 400;
		padding: 3px 6px;
	}

	.filters .tag button {
		font: inherit;
		border: 0;
		background: none;
		color: var(--muted);
		cursor: pointer;
		padding: 0 0 0 4px;
	}

	.ranges {
		display: inline-flex;
		gap: 2px;
	}

	.ranges button {
		font: inherit;
		font-size: 11px;
		font-weight: 600;
		padding: 4px 8px;
		color: var(--muted);
		background: var(--panel);
		border: 1px solid var(--line);
		border-radius: 3px;
		cursor: pointer;
	}

	.ranges button[aria-pressed='true'] {
		background: var(--link);
		border-color: var(--link);
		color: #fff;
	}

	.older {
		padding: 8px 12px;
	}
</style>
