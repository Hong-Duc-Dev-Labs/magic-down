// MAIN-world media sniffer adapted from Hong-Duc-Dev-Labs/magic-down.
// Runs at document_start in the page JS world to capture player metadata,
// GraphQL/API video variants, covers, HLS/DASH URLs, and DRM signals without
// breaking page scripts. Communicates strictly via window.postMessage.
(() => {
  const FLAG = '__magicdownMainSniffer';
  const win = window as unknown as Record<string, unknown>;
  if (win[FLAG]) return;
  Object.defineProperty(window, FLAG, { value: true, enumerable: false });

  const MSG = 'magicdown:media-sniff:v1';
  const READY_MSG = 'magicdown:media-sniff-ready:v1';
  const YT_MSG = 'magicdown:yt-player:v1';
  const YT_PROBE_MSG = 'magicdown:yt-probe:v1';
  const BILI_MSG = 'magicdown:bili-cover:v1';
  const BILI_PLAY_MSG = 'magicdown:bili-play:v1';
  const XHS_MSG = 'magicdown:xhs-note:v1';
  const X_MSG = 'magicdown:x-media:v1';
  const WEIBO_MSG = 'magicdown:weibo-group:v1';

  const MAX_ITEMS = 200;
  const MAX_URL = 4096;
  const MEDIA_PATH = /\.(?:mp4|m4s|m4v|m4a|webm|m3u8|mpd|mov|mkv)(?:$|[?#])/i;

  const host = (location.hostname || '').toLowerCase();
  const IS_YOUTUBE = /(?:^|\.)(?:youtube\.com|youtube-nocookie\.com)$/i.test(host);
  const IS_BILIBILI = /(?:^|\.)bilibili\.com$/i.test(host);
  const IS_XHS = /(?:^|\.)(?:xiaohongshu|rednote)\.com$/i.test(host);
  const IS_X = /(?:^|\.)(?:x\.com|twitter\.com)$/i.test(host);
  const IS_WEIBO = /(?:^|\.)(?:weibo\.com|weibo\.cn)$/i.test(host);

  interface SniffItem {
    u: string;
    k: string;
    m: string;
    t: number;
  }

  const items: SniffItem[] = [];
  const pending: SniffItem[] = [];
  const ytPayloads = new Map<string, Record<string, unknown>>();
  const xMediaCache = new Map<string, Record<string, unknown>>();
  const weiboCache = new Map<string, Record<string, unknown>>();
  const xhsNotes = new Map<string, Record<string, unknown>>();
  let latestBiliCover: Record<string, unknown> | null = null;
  let latestBiliPlay: Record<string, unknown> | null = null;

  let flushTimer = 0;
  let lastFlush = 0;

  function post(type: string, data: Record<string, unknown>): void {
    try {
      window.postMessage({ __mdSniff: type, ...data }, '*');
    } catch {
      // ignore teardown errors
    }
  }

  function flush(): void {
    flushTimer = 0;
    if (pending.length === 0) return;
    lastFlush = Date.now();
    post(MSG, { items: pending.splice(0, pending.length) });
  }

  function scheduleFlush(): void {
    if (flushTimer) return;
    const wait = Math.max(0, 150 - (Date.now() - lastFlush));
    flushTimer = window.setTimeout(flush, wait);
  }

  function isMediaUrl(value: string): boolean {
    if (!value || value.length > MAX_URL) return false;
    if (!/^https?:/i.test(value)) return false;
    return MEDIA_PATH.test(value);
  }

  function note(url: string, kind: string, mime = ''): void {
    try {
      const safeUrl = String(url || '').slice(0, MAX_URL);
      const safeMime = String(mime || '').slice(0, 120);
      if (kind !== 'drm' && kind !== 'mime' && !isMediaUrl(safeUrl)) return;
      const entry: SniffItem = { u: safeUrl, k: kind, m: safeMime, t: Date.now() };
      items.push(entry);
      if (items.length > MAX_ITEMS) items.splice(0, items.length - MAX_ITEMS);
      pending.push(entry);
      if (pending.length > MAX_ITEMS) pending.splice(0, pending.length - MAX_ITEMS);
      scheduleFlush();
    } catch {
      // never break page code
    }
  }

  // --- YouTube playerResponse ------------------------------------------------
  function emitYTPlayerResponse(pr: Record<string, any>): void {
    try {
      if (!pr || typeof pr !== 'object') return;
      const vd = pr.videoDetails;
      const sd = pr.streamingData;
      if (!vd && !sd) return;
      const videoId = typeof vd?.videoId === 'string' ? vd.videoId.slice(0, 32) : '';
      const title = typeof vd?.title === 'string' ? vd.title.slice(0, 200) : '';
      const rawThumbs = Array.isArray(vd?.thumbnail?.thumbnails) ? vd.thumbnail.thumbnails : [];
      const thumbnails = rawThumbs
        .slice(0, 16)
        .filter((t: any) => t && typeof t.url === 'string' && t.url.trim())
        .map((t: any) => ({
          url: String(t.url).trim().slice(0, MAX_URL),
          width: Number(t.width) || 0,
          height: Number(t.height) || 0,
        }));
      const allFormats = [
        ...(Array.isArray(sd?.formats) ? sd.formats : []),
        ...(Array.isArray(sd?.adaptiveFormats) ? sd.adaptiveFormats : []),
      ];
      const drmDetected = allFormats.some(
        (f: any) => f && Array.isArray(f.drmFamilies) && f.drmFamilies.length > 0,
      );
      const payload = {
        videoId,
        title,
        isLive: Boolean(vd?.isLiveContent),
        drmDetected,
        thumbnails,
      };
      const key = videoId || '_latest';
      ytPayloads.set(key, payload);
      if (ytPayloads.size > 10) {
        const first = ytPayloads.keys().next().value;
        if (first) ytPayloads.delete(first);
      }
      post(YT_MSG, { payload });
    } catch {
      // ignore
    }
  }

  function probeYouTubePlayers(): void {
    if (!IS_YOUTUBE) return;
    try {
      for (const id of ['movie_player', 'shorts-player', 'c4-player']) {
        const el = document.getElementById(id) as unknown as { getPlayerResponse?: () => any } | null;
        if (el && typeof el.getPlayerResponse === 'function') {
          const pr = el.getPlayerResponse();
          if (pr) emitYTPlayerResponse(pr);
        }
      }
      if (win.ytInitialPlayerResponse) {
        emitYTPlayerResponse(win.ytInitialPlayerResponse as Record<string, any>);
      }
    } catch {
      // ignore
    }
  }

  // --- Bilibili cover & __playinfo__ -----------------------------------------
  function isBilibiliPlayUrl(url: string): boolean {
    try {
      const p = new URL(url, location.href).pathname.toLowerCase();
      return (
        p === '/x/player/wbi/playurl' ||
        p === '/x/player/playurl' ||
        p === '/x/player/v2/playurl' ||
        p === '/pgc/player/web/playurl' ||
        p === '/pgc/player/web/v2/playurl'
      );
    } catch {
      return false;
    }
  }

  function emitBilibiliPlayInfo(raw: any): void {
    try {
      if (!raw || typeof raw !== 'object') return;
      const data =
        (raw.data && typeof raw.data === 'object' && raw.data) ||
        (raw.result && typeof raw.result === 'object' && raw.result) ||
        raw;
      const dash = data.dash && typeof data.dash === 'object' ? data.dash : null;
      const durl = Array.isArray(data.durl) ? data.durl : [];
      if (!dash && durl.length === 0) return;

      const videos = Array.isArray(dash?.video)
        ? dash.video.slice(0, 32).map((t: any) => ({
            id: Number(t?.id) || 0,
            height: Number(t?.height) || 0,
            width: Number(t?.width) || 0,
            bandwidth: Number(t?.bandwidth) || 0,
            codecs: typeof t?.codecs === 'string' ? t.codecs.slice(0, 48) : '',
            frameRate: typeof t?.frameRate === 'string' ? t.frameRate.slice(0, 16) : '',
          }))
        : [];
      const durlList = durl
        .slice(0, 6)
        .map((s: any) => ({
          url: normalizeHttp(s?.url),
          size: Number(s?.size) || 0,
        }))
        .filter((s: any) => Boolean(s.url));

      if (videos.length === 0 && durlList.length === 0) return;
      latestBiliPlay = {
        pageUrl: location.href,
        title: (document.title || '').slice(0, 200),
        videos,
        durl: durlList,
      };
      post(BILI_PLAY_MSG, { payload: latestBiliPlay });
    } catch {
      // ignore
    }
  }

  function probeBilibiliState(): void {
    if (!IS_BILIBILI) return;
    try {
      const st = win.__INITIAL_STATE__ as Record<string, any> | undefined;
      if (st && typeof st === 'object') {
        const raw = st.videoData?.pic || st.epInfo?.cover || st.mediaInfo?.cover || '';
        if (typeof raw === 'string' && raw.trim()) {
          const url = raw.trim().startsWith('//') ? `https:${raw.trim()}` : raw.trim();
          latestBiliCover = {
            pageUrl: location.href,
            title: (document.title || '').slice(0, 200),
            cover: url.slice(0, MAX_URL),
          };
          post(BILI_MSG, { payload: latestBiliCover });
        }
      }
      if (win.__playinfo__) {
        emitBilibiliPlayInfo(win.__playinfo__);
      }
    } catch {
      // ignore
    }
  }

  // --- Xiaohongshu cover -----------------------------------------------------
  function unwrapVueRef(val: any): any {
    if (val && typeof val === 'object') {
      if ('_rawValue' in val && val._rawValue && typeof val._rawValue === 'object') {
        return val._rawValue;
      }
      if ('value' in val && val.value && typeof val.value === 'object' && !('note' in val)) {
        return val.value;
      }
    }
    return val;
  }

  function normalizeHttp(raw: unknown): string {
    if (typeof raw !== 'string') return '';
    let s = raw.trim();
    if (!s) return '';
    if (s.startsWith('//')) s = `https:${s}`;
    return /^https?:\/\//i.test(s) ? s.slice(0, MAX_URL) : '';
  }

  function pickXhsCover(img: any): string {
    if (!img) return '';
    if (typeof img === 'string') return normalizeHttp(img);
    if (typeof img !== 'object') return '';
    const direct = normalizeHttp(img.urlDefault || img.url_default);
    if (direct) return direct;
    const list = Array.isArray(img.infoList)
      ? img.infoList
      : Array.isArray(img.info_list)
        ? img.info_list
        : [];
    const dft = list.find(
      (it: any) => it && String(it.imageScene || it.image_scene || '').toUpperCase() === 'WB_DFT',
    );
    if (dft?.url) {
      const u = normalizeHttp(dft.url);
      if (u) return u;
    }
    for (const it of list) {
      const u = normalizeHttp(it?.url);
      if (u) return u;
    }
    return normalizeHttp(img.urlPre || img.url_pre || img.url);
  }

  function extractXhsVideoStreams(n: any): Array<Record<string, unknown>> {
    const stream = n?.video?.media?.stream;
    if (!stream || typeof stream !== 'object') return [];
    const out: Array<Record<string, unknown>> = [];
    const seen = new Set<string>();
    for (const codec of ['h264', 'h265', 'av1']) {
      const list = Array.isArray(stream[codec]) ? stream[codec] : [];
      for (const item of list) {
        if (!item || typeof item !== 'object') continue;
        const url = normalizeHttp(item.masterUrl || item.master_url || item.url);
        if (!url || seen.has(url)) continue;
        seen.add(url);
        const h = Number(item.height) || 0;
        const w = Number(item.width) || 0;
        const qualityH = h > 0 && w > 0 ? Math.min(h, w) : h || w;
        out.push({
          url,
          height: qualityH,
          bitrate: Number(item.videoBitrate || item.avgBitrate) || 0,
          size: Number(item.size) || 0,
          codec,
        });
      }
    }
    return out;
  }

  function emitXhsNote(noteId: string, rawNote: any): void {
    const n = unwrapVueRef(rawNote);
    if (!n || typeof n !== 'object') return;
    const imgs = Array.isArray(n.imageList)
      ? n.imageList
      : Array.isArray(n.image_list)
        ? n.image_list
        : [];
    const url = (imgs.length > 0 ? pickXhsCover(imgs[0]) : '') || pickXhsCover(n.cover);
    const videos = extractXhsVideoStreams(n);
    const id = String(noteId || n.noteId || n.note_id || n.id || '').slice(0, 48);
    if (!id || (!url && videos.length === 0)) return;
    const rec = {
      noteId: id,
      title: String(n.title || n.displayTitle || n.display_title || n.desc || '')
        .trim()
        .slice(0, 200),
      url,
      videos,
    };
    xhsNotes.set(id, rec);
    if (xhsNotes.size > 60) {
      const first = xhsNotes.keys().next().value;
      if (first) xhsNotes.delete(first);
    }
    post(XHS_MSG, { notes: [rec] });
  }

  function probeXiaohongshuState(): void {
    if (!IS_XHS) return;
    try {
      const st = unwrapVueRef(win.__INITIAL_STATE__);
      if (!st || typeof st !== 'object') return;
      const detailMap = unwrapVueRef(unwrapVueRef(st.note)?.noteDetailMap);
      if (detailMap && typeof detailMap === 'object') {
        for (const [k, v] of Object.entries(detailMap)) {
          const entry = unwrapVueRef(v);
          emitXhsNote(k, entry?.note || entry);
        }
      }
      const feeds = unwrapVueRef(unwrapVueRef(st.feed)?.feeds);
      if (Array.isArray(feeds)) {
        for (const item of feeds.slice(0, 40)) {
          if (item && typeof item === 'object') {
            emitXhsNote(
              item.id || item.noteId || item.note_id || '',
              item.noteCard || item.note_card || item.note,
            );
          }
        }
      }
    } catch {
      // ignore
    }
  }

  // --- X / Twitter GraphQL video_info extraction -----------------------------
  function isXApiUrl(url: string): boolean {
    try {
      const u = new URL(url, location.href);
      const h = u.hostname.toLowerCase();
      if (h !== 'x.com' && !h.endsWith('.x.com') && h !== 'twitter.com' && !h.endsWith('.twitter.com')) {
        return false;
      }
      const p = u.pathname.toLowerCase();
      return (
        p.startsWith('/i/api/graphql/') ||
        p.startsWith('/i/api/1.1/') ||
        p.startsWith('/i/api/2/') ||
        p.startsWith('/graphql/')
      );
    } catch {
      return false;
    }
  }

  function inspectXApiText(text: string): void {
    if (!text || text.length > 8 * 1024 * 1024 || !text.includes('video_info')) return;
    let data: unknown;
    try {
      data = JSON.parse(text);
    } catch {
      return;
    }
    if (!data || typeof data !== 'object') return;

    const batch: Record<string, unknown>[] = [];
    const seen = new Set<string>();
    const stack: Array<{ node: any; ctx: { tweetId: string; text: string; screenName: string } }> = [
      { node: data, ctx: { tweetId: '', text: '', screenName: '' } },
    ];
    let guard = 0;

    while (stack.length > 0 && guard < 60_000) {
      guard++;
      const frame = stack.pop()!;
      const node = frame.node;
      let ctx = frame.ctx;
      if (!node || typeof node !== 'object') continue;

      if (Array.isArray(node)) {
        for (let i = node.length - 1; i >= 0; i--) stack.push({ node: node[i], ctx });
        continue;
      }

      if (node.rest_id || node.legacy?.id_str || node.id_str) {
        const target =
          node.__typename === 'TweetWithVisibilityResults' && node.tweet ? node.tweet : node;
        const legacy = target.legacy || target;
        const tid = String(target.rest_id || legacy.id_str || legacy.id || '').trim();
        if (tid && /^\d{5,25}$/.test(tid)) {
          const txt = String(legacy.full_text || legacy.text || '').slice(0, 200);
          const userObj = target.core?.user_results?.result || target.user;
          const userLeg = userObj?.legacy || userObj?.core || userObj;
          const sn = typeof userLeg?.screen_name === 'string' ? userLeg.screen_name.slice(0, 64) : '';
          ctx = {
            tweetId: tid.slice(0, 32),
            text: txt || ctx.text,
            screenName: sn || ctx.screenName,
          };
        }
      }

      if (Array.isArray(node.video_info?.variants) && node.video_info.variants.length > 0) {
        const variants = node.video_info.variants
          .slice(0, 16)
          .filter((v: any) => v && typeof v.url === 'string' && /^https?:\/\//i.test(v.url))
          .map((v: any) => ({
            url: v.url.slice(0, MAX_URL),
            content_type: typeof v.content_type === 'string' ? v.content_type.slice(0, 64) : '',
            bitrate: Number(v.bitrate) || 0,
          }));
        if (variants.length > 0) {
          const mediaId = String(node.id_str || node.id || '').slice(0, 32);
          const posterUrl = normalizeHttp(node.media_url_https || node.media_url);
          const key = `${ctx.tweetId || 'unknown'}:${mediaId || posterUrl || variants[0].url}`;
          if (!seen.has(key)) {
            seen.add(key);
            const rec = {
              key,
              tweetId: ctx.tweetId,
              mediaId,
              posterUrl,
              text: ctx.text,
              screenName: ctx.screenName,
              width: Number(node.original_info?.width) || 0,
              height: Number(node.original_info?.height) || 0,
              variants,
            };
            xMediaCache.set(key, rec);
            if (xMediaCache.size > 80) {
              const first = xMediaCache.keys().next().value;
              if (first) xMediaCache.delete(first);
            }
            batch.push(rec);
          }
        }
        continue;
      }

      for (const k of Object.keys(node)) {
        if (k === 'ext_media_color' || k === 'features' || k === 'clientEventInfo') continue;
        const val = node[k];
        if (val && typeof val === 'object') stack.push({ node: val, ctx });
      }
    }

    if (batch.length > 0) post(X_MSG, { entries: batch });
  }

  // --- Weibo playback_list extraction ----------------------------------------
  function inspectWeiboText(text: string): void {
    if (!text || text.length > 6 * 1024 * 1024 || !text.includes('playback_list')) return;
    let data: unknown;
    try {
      data = JSON.parse(text);
    } catch {
      return;
    }
    if (!data || typeof data !== 'object') return;

    const groups: Record<string, unknown>[] = [];
    const stack: Array<{ node: any; pagePic: string }> = [{ node: data, pagePic: '' }];
    let guard = 0;

    while (stack.length > 0 && guard < 40_000) {
      guard++;
      const { node, pagePic } = stack.pop()!;
      if (!node || typeof node !== 'object') continue;
      if (Array.isArray(node)) {
        for (const el of node) stack.push({ node: el, pagePic });
        continue;
      }
      const nextPic =
        normalizeHttp(
          node.big_pic_info?.pic_big?.url ||
            node.pic_info?.pic_big?.url ||
            node.page_pic?.url ||
            node.page_pic ||
            node.cover_image,
        ) || pagePic;

      if (Array.isArray(node.playback_list) && node.playback_list.length > 0) {
        const variants: Array<Record<string, unknown>> = [];
        for (const entry of node.playback_list) {
          const info = entry?.play_info;
          const meta = entry?.meta;
          const url = normalizeHttp(info?.url);
          if (!url) continue;
          const mime = String(info?.mime || '').toLowerCase();
          const label = String(meta?.quality_label || meta?.label || '');
          if (mime.startsWith('image/') || /thumb|scrubber/i.test(label)) continue;
          const isHls = /\.m3u8(?:$|[?#])/i.test(url) || /mpegurl/i.test(mime);
          const hMatch = label.match(/(\d{3,4})p/i);
          const height = hMatch
            ? Number(hMatch[1])
            : Math.min(Number(info?.width) || 0, Number(info?.height) || 0);
          variants.push({
            url,
            height,
            quality: height >= 144 ? `${height}p` : label || 'Original',
            size: Number(info?.size || meta?.size) || 0,
            format: isHls ? 'HLS' : 'MP4',
            isHls,
          });
        }
        if (variants.length > 0) {
          const mediaId = String(node.media_id || node.media_id_str || node.object_id || '');
          const id = mediaId || String(variants[0].url);
          const rec = { id, mediaId, variants, thumb: nextPic || null };
          weiboCache.set(id, rec);
          if (weiboCache.size > 50) {
            const first = weiboCache.keys().next().value;
            if (first) weiboCache.delete(first);
          }
          groups.push(rec);
        }
      }

      for (const k of Object.keys(node)) {
        if (k === 'pic_infos' || k === 'user' || k === 'annotations') continue;
        const val = node[k];
        if (val && typeof val === 'object') stack.push({ node: val, pagePic: nextPic });
      }
    }

    if (groups.length > 0) post(WEIBO_MSG, { groups: groups.slice(0, 30) });
  }

  // --- Replay handshake for content script mounted at document_idle ----------
  function replay(): void {
    if (items.length > 0) post(MSG, { replay: true, items: items.slice(-MAX_ITEMS) });
    if (IS_YOUTUBE) {
      for (const payload of ytPayloads.values()) post(YT_MSG, { replay: true, payload });
      probeYouTubePlayers();
    }
    if (IS_BILIBILI) {
      if (latestBiliCover) post(BILI_MSG, { replay: true, payload: latestBiliCover });
      if (latestBiliPlay) post(BILI_PLAY_MSG, { replay: true, payload: latestBiliPlay });
      probeBilibiliState();
    }
    if (IS_XHS) {
      if (xhsNotes.size > 0) post(XHS_MSG, { replay: true, notes: Array.from(xhsNotes.values()) });
      probeXiaohongshuState();
    }
    if (IS_X && xMediaCache.size > 0) {
      post(X_MSG, { replay: true, entries: Array.from(xMediaCache.values()) });
    }
    if (IS_WEIBO && weiboCache.size > 0) {
      post(WEIBO_MSG, { replay: true, groups: Array.from(weiboCache.values()) });
    }
  }

  window.addEventListener('message', (ev) => {
    if (ev.source !== window || !ev.data) return;
    const tag = (ev.data as Record<string, unknown>).__mdSniff;
    if (tag === READY_MSG) replay();
    else if (tag === YT_PROBE_MSG) probeYouTubePlayers();
  });

  if (IS_YOUTUBE) {
    document.addEventListener('DOMContentLoaded', probeYouTubePlayers, { passive: true });
    window.addEventListener('yt-navigate-finish', probeYouTubePlayers, { passive: true });
    window.addEventListener('yt-page-data-updated', probeYouTubePlayers, { passive: true });
  }
  if (IS_BILIBILI) {
    document.addEventListener('DOMContentLoaded', probeBilibiliState, { passive: true });
  }
  if (IS_XHS) {
    document.addEventListener('DOMContentLoaded', probeXiaohongshuState, { passive: true });
  }

  function wrapMethod(owner: any, name: string, factory: (orig: Function) => Function): void {
    try {
      if (!owner || typeof owner[name] !== 'function') return;
      const wrapped = factory(owner[name]);
      Object.defineProperty(owner, name, {
        value: wrapped,
        writable: true,
        configurable: true,
        enumerable: false,
      });
    } catch {
      // frozen API
    }
  }

  // --- Hook fetch / XHR / EME / HTMLMediaElement / PerformanceObserver -------
  wrapMethod(window, 'fetch', (orig) =>
    function (this: unknown, input: RequestInfo | URL) {
      const url = typeof input === 'string' ? input : (input as Request)?.url || '';
      if (url) note(url, 'fetch');
      const p: Promise<Response> = orig.apply(this, arguments);
      if (p && typeof p.then === 'function' && url) {
        if (IS_YOUTUBE && /\/youtubei\/v1\/player(?:$|\?)/i.test(url)) {
          p.then((r) => {
            if (r?.ok) void r.clone().json().then(emitYTPlayerResponse).catch(() => {});
          }).catch(() => {});
        } else if (IS_X && isXApiUrl(url)) {
          p.then((r) => {
            if (r?.ok) void r.clone().text().then(inspectXApiText).catch(() => {});
          }).catch(() => {});
        } else if (IS_WEIBO && /\/(?:ajax|tv\/api|api)\//i.test(url)) {
          p.then((r) => {
            if (r?.ok) void r.clone().text().then(inspectWeiboText).catch(() => {});
          }).catch(() => {});
        } else if (IS_BILIBILI && isBilibiliPlayUrl(url)) {
          p.then((r) => {
            if (r?.ok) void r.clone().json().then(emitBilibiliPlayInfo).catch(() => {});
          }).catch(() => {});
        } else if (IS_XHS && /\/api\/sns\/web\/v1\/(?:feed|homefeed|user_posted|search\/notes|note\/detail)/i.test(url)) {
          p.then((r) => {
            if (!r?.ok) return;
            void r
              .clone()
              .json()
              .then((j: any) => {
                const list = j?.data?.items || j?.items || [];
                if (Array.isArray(list)) {
                  for (const it of list.slice(0, 40)) {
                    emitXhsNote(
                      it?.id || it?.note_id || '',
                      it?.note_card || it?.noteCard || it?.note || it,
                    );
                  }
                }
              })
              .catch(() => {});
          }).catch(() => {});
        }
      }
      return p;
    },
  );

  if (typeof XMLHttpRequest !== 'undefined') {
    wrapMethod(XMLHttpRequest.prototype, 'open', (orig) =>
      function (this: any, _method: string, url: string) {
        const safeUrl = String(url || '');
        if (safeUrl) note(safeUrl, 'xhr');
        this.__mdUrl = safeUrl;
        if (!this.__mdHooked) {
          this.__mdHooked = true;
          this.addEventListener('load', () => {
            try {
              const u = String(this.__mdUrl || '');
              const txt = typeof this.responseText === 'string' ? this.responseText : '';
              if (IS_YOUTUBE && /\/youtubei\/v1\/player(?:$|\?)/i.test(u)) {
                emitYTPlayerResponse(this.responseType === 'json' ? this.response : JSON.parse(txt));
              } else if (IS_X && isXApiUrl(u) && txt) {
                inspectXApiText(txt);
              } else if (IS_WEIBO && /\/(?:ajax|tv\/api|api)\//i.test(u) && txt) {
                inspectWeiboText(txt);
              } else if (IS_BILIBILI && isBilibiliPlayUrl(u) && txt) {
                emitBilibiliPlayInfo(this.responseType === 'json' ? this.response : JSON.parse(txt));
              } else if (
                IS_XHS &&
                /\/api\/sns\/web\/v1\/(?:feed|homefeed|user_posted|search\/notes|note\/detail)/i.test(u) &&
                txt
              ) {
                const j = this.responseType === 'json' ? this.response : JSON.parse(txt);
                const list = j?.data?.items || j?.items || [];
                if (Array.isArray(list)) {
                  for (const it of list.slice(0, 40)) {
                    emitXhsNote(
                      it?.id || it?.note_id || '',
                      it?.note_card || it?.noteCard || it?.note || it,
                    );
                  }
                }
              }
            } catch {
              // ignore
            }
          });
        }
        return orig.apply(this, arguments);
      },
    );
  }

  if (typeof navigator !== 'undefined' && typeof navigator.requestMediaKeySystemAccess === 'function') {
    wrapMethod(navigator, 'requestMediaKeySystemAccess', (orig) =>
      function (this: unknown, keySystem: string) {
        note('', 'drm', String(keySystem || ''));
        return orig.apply(this, arguments);
      },
    );
  }

  if (typeof HTMLMediaElement !== 'undefined') {
    const desc = Object.getOwnPropertyDescriptor(HTMLMediaElement.prototype, 'src');
    if (desc?.set && desc.get) {
      const origSet = desc.set;
      Object.defineProperty(HTMLMediaElement.prototype, 'src', {
        configurable: desc.configurable,
        enumerable: desc.enumerable,
        get: desc.get,
        set(val: string) {
          note(String(val || ''), 'src');
          return origSet.call(this, val);
        },
      });
    }
  }

  try {
    if (typeof PerformanceObserver === 'function') {
      const po = new PerformanceObserver((list) => {
        for (const entry of list.getEntries()) {
          if (entry?.name) note(entry.name, 'perf');
        }
      });
      po.observe({ type: 'resource', buffered: true });
    }
  } catch {
    // ignore
  }
})();
