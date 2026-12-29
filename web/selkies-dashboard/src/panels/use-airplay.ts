/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * Subscribe to the current connection's private receiver menu. Both the
 * catalog and panel read the same snapshot, including after a reconnect.
 * @module
 */
import { useSyncExternalStore } from "react";

/** Subscribe even while the menu is absent so a reconnect can bring it back. */
function subscribe(notify: () => void) {
  window.addEventListener("selkies-airplay", notify);
  return () => window.removeEventListener("selkies-airplay", notify);
}

export function useAirPlay() {
  return useSyncExternalStore(subscribe, () => window.selkiesAirPlay);
}
