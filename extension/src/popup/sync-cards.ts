export interface CardHooks<C, T> {
  create(item: T): C;
  update(card: C, item: T): void;
  mount(card: C): void;
  unmount(card: C): void;
}

/**
 * DOM-free reconciliation for the popup download list.
 * Removes cards no longer visible, creates missing ones, updates each card and
 * mounts every visible card in snapshot order (mount is expected to append/move).
 */
export function syncCards<T extends { id: string }, C>(
  cards: Map<string, C>,
  items: readonly T[],
  limit: number,
  hooks: CardHooks<C, T>,
): void {
  const visible = items.slice(0, limit);
  const keep = new Set(visible.map((item) => item.id));
  for (const [id, card] of Array.from(cards)) {
    if (!keep.has(id)) {
      hooks.unmount(card);
      cards.delete(id);
    }
  }
  for (const item of visible) {
    let card = cards.get(item.id);
    if (!card) {
      card = hooks.create(item);
      cards.set(item.id, card);
    }
    hooks.update(card, item);
    hooks.mount(card);
  }
}
