import { getIOSNativeState, beginIOSBackgroundTask, beginIOSGeneration, installIOSKeepRunning, installIOSLiveActivity } from "../../src/ts/iosNative";
import { beginDeferredMobileBackgroundTask } from "../../src/ts/mobileBackgroundTask";
import { updateDeviceSettings } from "../../src/ts/storage/deviceSettings";

/**
 * Live Activity arms, each from a home-screen launch. The page drives the product's tasks on its own
 * clock from the moment it is visible, and NativeUITests takes screenshots on a matching schedule.
 * - `screen`: kept tasks that start and end on screen, then a kept task through a departure.
 * - `always`: always keep running through a stay of a few minutes with routine work, a departure by locking the
 *   device with the app in front, then the setting turned off on screen.
 * - `killed`: a kept task the test kills while away, then a launch that must end the activity it left.
 * - `linger`: a kept task that ends 30 s into the stay away, so the activity ends with the app away.
 * Work that needs the app on screen begins at once, since a slow launch shortens the time before the test leaves.
 */
export const LIVE_ACTIVITY_ARMS = ["la-screen", "la-always", "la-killed", "la-linger"] as const;
export type LiveActivityArm = (typeof LIVE_ACTIVITY_ARMS)[number];

const pause = (ms: number) => new Promise((resolve) => setTimeout(resolve, ms));

export async function liveActivityContract(
  arm: LiveActivityArm,
  status: (text: string) => void,
  progress: (sample: unknown) => Promise<unknown>,
) {
  // The harness opens the synthetic store only on the first launch of an install, so the launch after the kill
  // leaves the settings as the first launch stored them.
  const relaunched = arm === "la-killed" && localStorage.getItem("la-killed-started") !== null;
  if (!relaunched) {
    updateDeviceSettings({
      iosKeepAliveDuringTasks: true,
      iosKeepRunningInBackground: arm === "la-always",
      iosLiveActivity: true,
    });
    installIOSLiveActivity();
  }
  if (arm === "la-always") installIOSKeepRunning();
  const started = performance.now();
  const since = () => Math.round(performance.now() - started);
  const events: [number, string][] = [];
  const mark = async (event: string) => {
    events.push([since(), event]);
    status(event);
    await progress({ at: since(), event, hidden: document.hidden }).catch(() => {});
  };
  const visibility: [number, string][] = [];
  document.addEventListener("visibilitychange", () => visibility.push([since(), document.visibilityState]));
  const until = (ms: number) => pause(Math.max(0, ms - since()));
  const hidden = () => new Promise<void>((resolve) => {
    const check = () => { if (document.hidden) { document.removeEventListener("visibilitychange", check); resolve(); } };
    document.addEventListener("visibilitychange", check);
  });
  const returned = () => new Promise<void>((resolve) => {
    let left = document.hidden;
    const check = () => {
      if (document.hidden) left = true;
      else if (left) { document.removeEventListener("visibilitychange", check); resolve(); }
    };
    document.addEventListener("visibilitychange", check);
  });
  const state = async (label: string) => {
    const native = await getIOSNativeState().catch(() => null);
    await mark(`${label}:available=${native?.liveActivitiesAvailable}:enabled=${native?.liveActivitiesEnabled}`);
  };
  await state("start");

  if (arm === "la-screen") {
    // A backup that starts and ends on screen.
    const backup = await beginIOSBackgroundTask("backup", undefined, () => void mark("backup-expired"));
    await mark("backup-begin:" + backup.protection.state);
    for (let percent = 0; percent <= 50 && since() < 10_000; percent += 10) {
      backup.progress(percent);
      await pause(2_000);
    }
    await backup.dispose(true);
    await mark("backup-end");
    // A response that starts and ends on screen.
    await until(14_000);
    const generation = await beginIOSGeneration();
    await mark("generation-begin:" + generation.admitted());
    generation.progress(1);
    await until(19_000);
    generation.progress(2);
    await until(24_000);
    await generation.dispose(true);
    await mark("generation-end");
    // A backup that runs through the departure and ends a few seconds after the return.
    await until(28_000);
    const back = returned();
    const kept = await beginIOSBackgroundTask("backup", undefined, () => void mark("kept-expired"));
    await mark("kept-begin:" + kept.protection.state);
    let percent = 0;
    let done = false;
    void back.then(() => { done = true; });
    while (!done && since() < 420_000) {
      kept.progress(Math.min(99, percent));
      percent += 1;
      await pause(2_000);
    }
    await mark("kept-returned");
    await pause(8_000);
    await kept.dispose(true);
    await mark("kept-end");
    await pause(10_000);
  } else if (arm === "la-always") {
    // On screen with only the option, then away; routine work begins 40 s into the stay.
    await hidden();
    const back = returned();
    await mark("left");
    await pause(40_000);
    const routine = await beginDeferredMobileBackgroundTask("sync");
    await mark("routine-begin:" + (routine.protection?.state ?? "none"));
    await pause(30_000);
    await routine.dispose();
    await mark("routine-end");
    await back;
    await mark("returned");
    await state("returned");
    // Locking the device with the app in front, then unlocking it, which brings the app back.
    const unlocked = returned();
    await hidden();
    await mark("locked");
    await unlocked;
    await mark("unlocked");
    // Turning the setting off on screen ends the activity while the app keeps running.
    await pause(6_000);
    updateDeviceSettings({ iosLiveActivity: false });
    await mark("setting-off");
    await pause(30_000);
  } else if (arm === "la-linger") {
    const kept = await beginIOSBackgroundTask("import", undefined, () => void mark("kept-expired"));
    await mark("kept-begin:" + kept.protection.state);
    kept.progress(null);
    await hidden();
    const back = returned();
    await mark("left");
    await pause(30_000);
    await kept.dispose(true);
    await mark("kept-end");
    await back;
    await mark("returned");
    await state("returned");
    await pause(15_000);
  } else if (relaunched) {
    // The launch after the kill: the activity the killed process left must end without new work.
    await mark("relaunched");
    await pause(30_000);
  } else {
    // Killed while away: the page only starts the work; the test ends the app.
    localStorage.setItem("la-killed-started", "1");
    const kept = await beginIOSBackgroundTask("export", undefined, () => void mark("kept-expired"));
    await mark("kept-begin:" + kept.protection.state);
    for (let percent = 0; since() < 600_000; percent = Math.min(99, percent + 1)) {
      kept.progress(percent);
      await pause(2_000);
    }
  }
  await state("end");
  return { arm, events, visibility };
}
