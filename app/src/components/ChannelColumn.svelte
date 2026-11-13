<script lang="ts">
  import { channelMeta } from '../lib/channels.ts';
  import { dnd } from '../lib/dnd.svelte.ts';
  import { engine } from '../lib/engine.svelte.ts';
  import type { ChannelEntry } from '../lib/protocol.ts';
  import { shortName } from '../lib/theme.ts';
  import AppChip from './AppChip.svelte';
  import Icon from './Icon.svelte';
  import MicAppChip from './MicAppChip.svelte';
  import VolumeSlider from './VolumeSlider.svelte';

  interface Props {
    ch: ChannelEntry;
    onopen: () => void;
    onsetup: () => void;
  }
  let { ch, onopen, onsetup }: Props = $props();

  const meta = $derived(channelMeta(ch.key)!);
  const isMic = $derived(ch.kind === 'mic');
  const p = (leaf: string) => `strip/${ch.strip}/${leaf}`;
  const muted = $derived(engine.get(p('mute')) > 0.5);
  // only programs that are running: a game you closed leaves the strip (its route is kept, so it
  // comes back here by itself the next time it starts)
  const apps = $derived(engine.appGroups.filter((a) => a.route === ch.key && a.sessions.length > 0));
  const micApps = $derived(isMic ? engine.micApps.filter((a) => a.routed && a.device_name) : []);
  const over = $derived(dnd.over === ch.key && dnd.drag !== null);
  const levels = $derived([engine.peakDb(p('peak_l')), engine.peakDb(p('peak_r'))]);
  const holds = $derived([engine.holdDb(p('peak_l')), engine.holdDb(p('peak_r'))]);
  // 0 (silence) .. 1 (loud): drives the strip's glow, so a channel that is playing stands out
  // on at once, off after 1.5 s of quiet: the frame does not flicker between words
  let playing = $state(false);
  $effect(() => {
    if (live > 0.15 && !muted) {
      playing = true;
      return;
    }
    const t = setTimeout(() => (playing = false), 1500);
    return () => clearTimeout(t);
  });
  // in quarter steps: the glow changes a few times a second at most, not with every reading
  const live = $derived(Math.round(Math.max(0, Math.min(1, (Math.max(levels[0], levels[1]) + 54) / 48)) * 4) / 4);
  const monitoring = $derived((engine.get(p('bus_mask')) & 1) === 1);
  const status = $derived(
    !ch.online
      ? isMic
        ? 'No microphone'
        : 'Not set up'
      : isMic
        ? micApps.length
          ? `${micApps.length} ${micApps.length === 1 ? 'app hears' : 'apps hear'} your voice`
          : shortName(ch.device_name ?? 'Microphone')
        : apps.length
          ? `${apps.length} ${apps.length === 1 ? 'app' : 'apps'}`
          : 'No apps yet',
  );
</script>

<section class="col panel" class:over class:offline={!ch.online} class:playing style:--c={meta.color} style:--track-w="44px" data-drop={ch.key} aria-label="{meta.name} channel">
  <i class="aura" aria-hidden="true" style:opacity={0.15 + live * 0.85}></i>
  <button class="head" onclick={onopen} title="Open {meta.name} settings">
    <span class="badge"><Icon name={meta.icon} size={17} /><i class="ring" aria-hidden="true"></i></span>
    <span class="txt">
      <strong>{meta.name}</strong>
      <small>{status}</small>
    </span>
    <span class="go"><Icon name="arrow" size={15} /></span>
  </button>

  <VolumeSlider
    db={engine.get(p('gain_db'))}
    {levels}
    {holds}
    color={meta.color}
    {muted}
    disabled={!ch.online}
    label="{meta.name} volume"
    onchange={(db) => engine.set(p('gain_db'), db)}
  />

  <div class="actions">
    <button class="round" class:on={muted} aria-pressed={muted} title={muted ? 'Unmute' : 'Mute'} aria-label="Mute {meta.name}" onclick={() => engine.toggle(p('mute'))}>
      <Icon name={muted ? 'mute' : 'volume'} size={17} />
    </button>
    {#if isMic}
      <button
        class="round"
        class:lit={monitoring}
        aria-pressed={monitoring}
        title={monitoring ? 'Stop hearing yourself' : 'Hear yourself (headphones only)'}
        aria-label="Hear yourself"
        onclick={() => engine.set(p('bus_mask'), engine.get(p('bus_mask')) ^ 1)}
      >
        <Icon name="headphones" size={17} />
      </button>
    {/if}
  </div>

  {#if isMic}
    <div class="apps" role="list" aria-label="Apps that hear your processed voice">
      {#each micApps as app (app.name)}
        <MicAppChip {app} compact />
      {:else}
        <span class="hint">{engine.hasAudioraMic ? 'Drop mic apps here' : 'No processed mic yet'}</span>
      {/each}
    </div>
  {:else}
    <div class="apps" role="list" aria-label="Apps in {meta.name}">
      {#each apps as app (app.name)}
        <AppChip {app} compact />
      {:else}
        {#if ch.online}
          <span class="hint">Drop apps here</span>
        {:else}
          <button class="setup" onclick={onsetup}>Set up</button>
        {/if}
      {/each}
    </div>
  {/if}
</section>

<style>
  .col {
    flex: 1 1 0;
    min-width: 150px;
    display: flex;
    flex-direction: column;
    gap: 14px;
    padding: 12px 12px 14px;
    min-height: 0;
    overflow: hidden;
    transition: border-color 0.15s, box-shadow 0.2s, background 0.2s;
  }

  .col::before {
    content: '';
    position: absolute;
    inset: 0 0 auto 0;
    height: 120px;
    border-radius: var(--r-lg) var(--r-lg) 0 0;
    background: radial-gradient(160px 90px at 50% 0%, color-mix(in oklab, var(--c) 14%, transparent), transparent 75%);
    pointer-events: none;
  }

  /* a soft light from the top that grows with the channel's level */
  .aura {
    position: absolute;
    inset: 0;
    border-radius: inherit;
    pointer-events: none;
    background:
      radial-gradient(120% 55% at 50% 0%, color-mix(in oklab, var(--c) 26%, transparent), transparent 70%),
      linear-gradient(0deg, color-mix(in oklab, var(--c) 10%, transparent), transparent 35%);
    /* steps, not animations: a level-driven transition restarts with every reading */
  }

  .col.playing {
    border-color: color-mix(in oklab, var(--c) 34%, var(--glass-line));
  }

  .col.over {
    border-color: color-mix(in oklab, var(--c) 70%, transparent);
    box-shadow: var(--shadow-2), 0 0 0 1px color-mix(in oklab, var(--c) 40%, transparent), 0 0 34px -8px var(--c);
  }

  .head {
    position: relative;
    display: flex;
    align-items: center;
    gap: 10px;
    padding: 6px;
    margin: -4px -4px 0;
    border: 0;
    border-radius: 12px;
    background: none;
    color: var(--text);
    text-align: left;
    transition: background 0.15s;
  }

  /* a hairline under the name, in the channel's colour fading out */
  .head::after {
    content: '';
    position: absolute;
    left: 6px;
    right: 6px;
    bottom: -8px;
    height: 1px;
    background: linear-gradient(90deg, color-mix(in oklab, var(--c) 55%, transparent), transparent 85%);
  }

  .head:hover {
    background: color-mix(in oklab, var(--c) 10%, transparent);
  }

  .badge {
    position: relative;
    flex: none;
    width: 36px;
    height: 36px;
    border-radius: 11px;
    display: grid;
    place-items: center;
    color: var(--c);
    background: color-mix(in oklab, var(--c) 15%, transparent);
  }

  /* lit while the channel plays */
  .ring {
    position: absolute;
    inset: -4px;
    border-radius: 14px;
    border: 1.5px solid var(--c);
    opacity: 0;
    transform: scale(0.9);
    transition: opacity 0.2s, transform 0.2s;
  }

  .playing .ring {
    opacity: 0.55;
    transform: scale(1);
  }

  @media (prefers-reduced-motion: reduce) {
    .playing .ring {
      animation: none;
    }
  }

  .txt {
    flex: 1;
    min-width: 0;
    display: flex;
    flex-direction: column;
  }

  strong {
    font-size: 14.5px;
    font-weight: 700;
    letter-spacing: -0.01em;
  }

  small {
    font-size: 11px;
    color: var(--muted);
    white-space: nowrap;
    overflow: hidden;
    text-overflow: ellipsis;
  }

  .offline small {
    color: var(--warn);
  }

  .go {
    color: var(--faint);
    transition: color 0.15s, transform 0.15s;
  }

  .head:hover .go {
    color: var(--c);
    transform: translateX(2px);
  }

  .actions {
    display: flex;
    justify-content: center;
    gap: 10px;
  }

  .round {
    width: 40px;
    height: 40px;
    border-radius: 50%;
    display: grid;
    place-items: center;
    padding: 0;
    border: 1px solid var(--line-2);
    background: var(--bg-2);
    color: var(--text-2);
    transition: all 0.15s;
  }

  .round:hover {
    color: var(--text);
    border-color: var(--line-3);
  }

  .round.on {
    color: #fff;
    background: var(--bad);
    border-color: transparent;
    box-shadow: 0 0 16px -4px var(--bad);
  }

  .round.lit {
    color: var(--c);
    border-color: color-mix(in oklab, var(--c) 60%, transparent);
    background: color-mix(in oklab, var(--c) 14%, transparent);
  }

  /* a fader of a comfortable length, centred in whatever height the strip has */
  /* fader, level and mute as one group in the middle of the strip, the apps at its foot */
  .col > :global(.vol) {
    flex: 1 1 auto;
    max-height: 340px;
    margin-top: auto;
  }

  .actions {
    margin-bottom: auto;
  }

  .apps {
    flex: none;
    min-height: 56px;
    max-height: 30%;
    overflow-y: auto;
    display: flex;
    flex-direction: column;
    gap: 5px;
    padding: 6px;
    border-radius: 12px;
    border: 1px solid transparent;
    background: rgba(0, 0, 0, 0.22);
    box-shadow: inset 0 1px 2px rgba(0, 0, 0, 0.4);
    transition: border-color 0.15s, background 0.15s;
  }

  .col.over .apps {
    border-color: var(--c);
    background: color-mix(in oklab, var(--c) 8%, transparent);
  }

  .hint {
    margin: auto;
    font-size: 11.5px;
    color: var(--faint);
  }

  .setup {
    margin: auto;
    height: 30px;
    padding: 0 16px;
    border-radius: 999px;
    border: 1px solid color-mix(in oklab, var(--warn) 40%, transparent);
    background: color-mix(in oklab, var(--warn) 10%, transparent);
    color: var(--warn);
    font-size: 12px;
    font-weight: 600;
  }

  .setup:hover {
    background: color-mix(in oklab, var(--warn) 18%, transparent);
  }

  @media (max-width: 1240px) {
    .col {
      min-width: 128px;
      padding: 10px 10px 12px;
    }

    .badge {
      width: 32px;
      height: 32px;
    }
  }

  @media (max-height: 780px) {
    .col {
      gap: 10px;
    }

    .apps {
      min-height: 48px;
    }

    .round {
      width: 34px;
      height: 34px;
    }
  }
</style>
