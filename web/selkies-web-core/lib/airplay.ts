/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * The primary controller's AirPlay menu, shared by both transports.
 *
 * The dashboard may mount after the menu arrives. Keep the latest snapshot on
 * the page and notify subscribers on every replacement. The code travels once
 * over the requesting connection and never enters a snapshot or page storage.
 * @module
 */

/** The controller's most recent private reply and its connection. */
export interface AirPlayMenu {
  targets: string[];
  active?: string;
  audio: boolean;
  state: string;
  send: (action: string) => void;
}

const states = ["idle", "connecting", "pin", "streaming", "busy", "unavailable", "format", "failed", "changed"];

/**
 * Accept a menu or an update for the current menu.
 * @param data The server's AirPlay message body.
 * @param send The originating channel's text sender.
 */
export function receiveAirPlay(data: Record<string, unknown>, send: (message: string) => void): void {
  const { state, targets, active, audio } = data;
  if (typeof state !== "string" || !states.includes(state)) return;
  if (Array.isArray(targets) && targets.length && targets.every((v: unknown): v is string => typeof v === "string")) {
    window.selkiesAirPlay = {
      targets, state, audio: audio === true,
      ...(typeof active === "string" ? { active } : {}),
      send: (action) => send("_airplay," + action),
    };
  } else if (window.selkiesAirPlay) {
    const menu = window.selkiesAirPlay;
    window.selkiesAirPlay = { ...menu, state, active: typeof active === "string" ? active : menu.active };
  } else {
    return;
  }
  window.dispatchEvent(new Event("selkies-airplay"));
}

/**
 * A hidden controller still supplies the TV's capture. Check at the time
 * the delayed pause would fire, including while the TV is waiting for a code.
 */
export function airPlayNeedsVideo(): boolean {
  const state = window.selkiesAirPlay?.state;
  return state === "connecting" || state === "pin" || state === "streaming";
}

/** Remove the old channel's controls immediately on disconnect. */
export function clearAirPlay(): void {
  if (!window.selkiesAirPlay) return;
  delete window.selkiesAirPlay;
  window.dispatchEvent(new Event("selkies-airplay"));
}
