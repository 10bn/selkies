/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * AirPlay controls for the primary display. The server supplies named receivers
 * to controllers and challenges just the page that started mirroring.
 * @module
 */
import { useState } from "react";
import { Input } from "@/components/ui/input";
import { ActionButton } from "@/panels/controls";
import { useAirPlay } from "@/panels/use-airplay";
import { t } from "@/i18n";

/** Unmount the field as soon as the challenge ends, including on cancellation. */
function PairingCode({ submit }: { submit: (code: string) => void }) {
  const [code, setCode] = useState("");
  return (
    <form className="flex flex-col gap-2" onSubmit={(event) => {
      event.preventDefault();
      if (/^[0-9]{4,8}$/.test(code)) {
        submit(code);
        setCode("");
      }
    }}>
      <label className="flex flex-col gap-2">
        {t("airplay.pin")}
        <Input type="password" inputMode="numeric" autoComplete="one-time-code" value={code}
          maxLength={8} required pattern="[0-9]{4,8}"
          onChange={(event) => setCode(event.target.value.replace(/[^0-9]/g, ""))}
          onKeyDown={(event) => event.stopPropagation()} onKeyUp={(event) => event.stopPropagation()} />
      </label>
      <ActionButton type="submit" variant="default" disabled={code.length < 4}>{t("airplay.pair")}</ActionButton>
    </form>
  );
}

/** One action per receiver when idle. Stop remains available throughout pairing. */
export function AirPlayPanel() {
  const menu = useAirPlay();
  if (!menu) return null;
  const { state, active, targets, send, audio } = menu;
  const message = audio && state === "idle" ? "idleAudio"
    : audio && state === "streaming" ? "streamingAudio" : state;
  const running = ["connecting", "pin", "streaming"].includes(state);
  return (
    <div className="flex flex-col gap-3 text-sm">
      {running && <strong className="break-words">{active}</strong>}
      <div role="status" aria-live="polite">
        {state === "pin" ? <PairingCode submit={(code) => send("pin," + code)} /> : t(`airplay.${message}`)}
      </div>
      {running
        ? <ActionButton type="button" onClick={() => send("stop")}>{t("airplay.stop")}</ActionButton>
        : targets.map((target, index) => (
          <ActionButton key={index} type="button" onClick={() => send("start," + index)}>{target}</ActionButton>
        ))}
    </div>
  );
}
