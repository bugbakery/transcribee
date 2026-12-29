const MINUTE = 60;
const HOUR = MINUTE * 60;
const DAY = HOUR * 24;

/**
 * Return a user-friendly string representing `time` in relation to `referenceTime`.
 * @param referenceTime The time to express `time` in relation to
 * @param time The time to display
 */
export function getRelativeTimeString(referenceTime: Date, time: Date): string {
  if (+time === 0) return 'never';

  const diff = Math.round(Math.abs(+time - +referenceTime) / 1000);

  console.info('time diff', diff, +time, +referenceTime);

  let absIntervalString;

  if (diff < MINUTE / 2) {
    absIntervalString = `${diff}s`;
  } else if (diff < MINUTE) {
    absIntervalString = '<1 min';
  } else if (diff < HOUR) {
    absIntervalString = `${Math.round(diff / MINUTE)} min`;
  } else if (diff < DAY) {
    absIntervalString = `${Math.round(diff / HOUR)} hrs`;
  } else {
    absIntervalString = `${Math.round(diff / DAY)} days`;
  }

  return referenceTime < time ? `in ${absIntervalString}` : `${absIntervalString} ago`;
}
