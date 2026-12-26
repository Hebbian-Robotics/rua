import { memo, useEffect, useEffectEvent, useRef, useState } from "react";
import uPlot from "uplot";
import "uplot/dist/uPlot.min.css";
import { commandPlan, commandWasLimited, type RobotState } from "hebbian-rua";
import { radiansToDegrees } from "../../shared/measurements.js";
import { serverConnection } from "../../viewer-connection.js";
import { hasJointMeasurements, type StateTrack } from "./state-track.js";

const JOINT_TICK_INCREMENTS = [15, 30, 45, 90, 180].map(
  (degrees) => (degrees * Math.PI) / 180,
);

const JOINT_COLORS = [
  "--joint-1",
  "--joint-2",
  "--joint-3",
  "--joint-4",
  "--joint-5",
  "--joint-6",
  "--joint-7",
  "--joint-8",
];

function createTelemetryPlot(
  element: HTMLDivElement,
  startTime: number,
  seek: { current: ((time: number) => void) | undefined },
  series: uPlot.Series[],
  verticalRange: [number, number],
  verticalAxis: uPlot.Axis = {},
) {
  const plot = new uPlot(
    {
      width: Math.max(160, element.clientWidth),
      height: 200,
      legend: { show: false },
      scales: { x: { time: false }, y: { range: verticalRange } },
      axes: [
        {
          stroke: () => getComputedStyle(element).color,
          values: (_chart, ticks) =>
            ticks.map((tick) =>
              startTime === 0
                ? new Date(tick * 1000).toLocaleTimeString()
                : `${Math.floor(tick / 60)}:${String(Math.floor(tick % 60)).padStart(2, "0")}`,
            ),
        },
        { stroke: () => getComputedStyle(element).color, ...verticalAxis },
      ],
      series,
    },
    [[], ...series.slice(1).map(() => [])] as uPlot.AlignedData,
    element,
  );
  function click(event: MouseEvent): void {
    seek.current?.(startTime + plot.posToVal(event.offsetX, "x"));
  }
  plot.over.addEventListener("click", click);
  const observer = new ResizeObserver(() =>
    plot.setSize({ width: Math.max(160, element.clientWidth), height: 200 }),
  );
  observer.observe(element);
  return {
    plot,
    dispose: () => {
      observer.disconnect();
      plot.over.removeEventListener("click", click);
      plot.destroy();
    },
  };
}

function JointChart({
  controlGroup,
  times,
  startTime,
  currentTime,
  showTarget,
  showCommanded,
  onSeek,
}: {
  controlGroup: StateTrack["controlGroups"][number];
  times: number[];
  startTime: number;
  currentTime: number;
  showTarget: boolean;
  showCommanded: boolean;
  onSeek?: (time: number) => void;
}) {
  const container = useRef<HTMLDivElement>(null);
  const chart = useRef<uPlot | null>(null);
  const seek = useRef(onSeek);
  seek.current = onSeek;
  const { jointNames } = controlGroup;
  const namesKey = JSON.stringify(jointNames);
  const readSeriesVisibility = useEffectEvent(() => ({
    showTarget,
    showCommanded,
  }));
  useEffect(() => {
    const element = container.current;
    if (!element) return;
    const names: string[] = JSON.parse(namesKey);
    const visibility = readSeriesVisibility();
    const colors = getComputedStyle(element);
    const jointColor = (index: number) =>
      colors.getPropertyValue(
        JOINT_COLORS[index % JOINT_COLORS.length] ?? "--ink",
      );
    const series: uPlot.Series[] = [{}];
    for (const [index, name] of names.entries())
      series.push({
        label: name,
        stroke: () => jointColor(index),
        width: 1.25,
      });
    for (const [index, name] of names.entries())
      series.push({
        label: `${name} destination`,
        show: visibility.showTarget,
        stroke: () => jointColor(index),
        width: 1,
        dash: [4, 4],
      });
    for (const [index, name] of names.entries())
      series.push({
        label: `${name} commanded`,
        show: visibility.showCommanded,
        stroke: () => jointColor(index),
        width: 1,
        dash: [1, 3],
      });
    const { plot, dispose } = createTelemetryPlot(
      element,
      startTime,
      seek,
      series,
      [-Math.PI, Math.PI],
      {
        incrs: JOINT_TICK_INCREMENTS,
        values: (_chart, ticks) =>
          ticks.map((radians) => `${Math.round(radiansToDegrees(radians))}°`),
      },
    );
    chart.current = plot;
    return () => {
      dispose();
      chart.current = null;
    };
  }, [namesKey, startTime]);
  useEffect(() => {
    const plot = chart.current;
    if (!plot) return;
    const values = [
      times.map((time) => time - startTime),
      ...controlGroup.measuredJoints,
      ...jointNames.map((_, index) =>
        controlGroup.destinationJoints.map((joints) => joints?.[index] ?? null),
      ),
      ...controlGroup.commandedJoints,
    ];
    plot.setData(values as uPlot.AlignedData);
    if (
      times.length > 1 &&
      currentTime >= (times[0] ?? 0) &&
      currentTime <= (times.at(-1) ?? 0)
    )
      plot.setCursor({
        left: plot.valToPos(currentTime - startTime, "x"),
        top: -10,
      });
  }, [controlGroup, jointNames, times, startTime, currentTime]);
  useEffect(() => {
    const plot = chart.current;
    if (!plot) return;
    const count = jointNames.length;
    plot.batch(() => {
      for (let index = 0; index < count; index += 1) {
        plot.setSeries(1 + count + index, { show: showTarget });
        plot.setSeries(1 + 2 * count + index, { show: showCommanded });
      }
    });
  }, [jointNames.length, showTarget, showCommanded]);
  return (
    <section className="joint-chart">
      <h3>{controlGroup.controlGroup} · joint angles</h3>
      <div className="joint-legend">
        {jointNames.map((name, index) => (
          <span
            key={name}
            style={{
              color: `var(${JOINT_COLORS[index % JOINT_COLORS.length]})`,
            }}
          >
            {name}
          </span>
        ))}
      </div>
      <p>Measured · destination dashed · commanded dotted</p>
      <div className="chart-plot" ref={container} />
    </section>
  );
}

function GripperChart({
  controlGroup,
  times,
  startTime,
  onSeek,
}: {
  controlGroup: StateTrack["controlGroups"][number];
  times: number[];
  startTime: number;
  onSeek?: (time: number) => void;
}) {
  const container = useRef<HTMLDivElement>(null);
  const chart = useRef<uPlot | null>(null);
  const seek = useRef(onSeek);
  const latestSampleTime = times.at(-1);
  seek.current = onSeek;
  useEffect(() => {
    const element = container.current;
    if (!element) return;
    const { plot, dispose } = createTelemetryPlot(
      element,
      startTime,
      seek,
      [
        {},
        {
          label: "Gripper",
          stroke: () =>
            getComputedStyle(element).getPropertyValue("--accent-ink"),
          width: 1.5,
        },
      ],
      [0, 1],
      {
        values: (_chart, ticks) =>
          ticks.map((tick) => `${Math.round(tick * 100)}%`),
      },
    );
    chart.current = plot;
    return () => {
      dispose();
      chart.current = null;
    };
  }, [startTime]);
  useEffect(() => {
    if (latestSampleTime === undefined) return;
    chart.current?.setData([
      times.map((time) => time - startTime),
      controlGroup.gripperOpening,
    ] as uPlot.AlignedData);
  }, [controlGroup, times, startTime, latestSampleTime]);
  return (
    <section className="joint-chart">
      <h3>{controlGroup.controlGroup} · gripper opening</h3>
      <p>Measured opening</p>
      <div className="chart-plot" ref={container} />
    </section>
  );
}

export function JointCharts({
  track,
  startTime,
  currentTime,
  showTarget,
  showCommanded,
  onSeek,
}: {
  track: StateTrack;
  startTime: number;
  currentTime: number;
  showTarget: boolean;
  showCommanded: boolean;
  onSeek?: (time: number) => void;
}) {
  return (
    <div className="joint-charts">
      {track.controlGroups.map((controlGroup) => (
        <JointChart
          key={controlGroup.controlGroup}
          controlGroup={controlGroup}
          times={track.times}
          startTime={startTime}
          currentTime={currentTime}
          showTarget={showTarget}
          showCommanded={showCommanded}
          onSeek={onSeek}
        />
      ))}
      {track.controlGroups
        .filter((controlGroup) =>
          controlGroup.gripperOpening.some((opening) => opening !== null),
        )
        .map((controlGroup) => (
          <GripperChart
            key={`${controlGroup.controlGroup}-gripper`}
            controlGroup={controlGroup}
            times={track.times}
            startTime={startTime}
            onSeek={onSeek}
          />
        ))}
    </div>
  );
}

function appendState(
  track: StateTrack | null,
  state: RobotState,
  now: number,
): StateTrack {
  const compatible =
    track &&
    track.controlGroups.length === state.control_groups.length &&
    track.controlGroups.every((series, index) => {
      const group = state.control_groups[index];
      return (
        group?.control_group === series.controlGroup &&
        group.joint_names.length === series.jointNames.length &&
        series.jointNames.every(
          (name, index) => name === group.joint_names[index],
        )
      );
    });
  const current: StateTrack =
    compatible && track
      ? track
      : {
          times: [],
          controlGroups: state.control_groups.map((controlGroup) => ({
            controlGroup: controlGroup.control_group,
            basePose: controlGroup.base_pose,
            jointNames: controlGroup.joint_names,
            measuredJoints: controlGroup.joint_names.map(() => []),
            commandedJoints: controlGroup.joint_names.map(() => []),
            destinationJoints: [],
            destinationLimited: [],
            gripperOpening: [],
          })),
        };
  current.times.push(now);
  for (const sample of current.controlGroups) {
    const controlGroup = state.control_groups.find(
      (candidate) => candidate.control_group === sample.controlGroup,
    );
    const feedback =
      controlGroup && hasJointMeasurements(controlGroup) ? controlGroup : null;
    sample.measuredJoints.forEach((series, index) => {
      series.push(feedback?.measured_joints[index] ?? null);
    });
    sample.commandedJoints.forEach((series, index) => {
      series.push(controlGroup?.commanded_joints?.[index] ?? null);
    });
    sample.destinationJoints.push(
      commandPlan(controlGroup?.active_command)?.destination_joints ?? null,
    );
    sample.destinationLimited.push(
      commandWasLimited(controlGroup?.active_command),
    );
    sample.gripperOpening.push(feedback?.gripper_opening ?? null);
  }
  while (current.times.length > 1200 || (current.times[0] ?? now) < now - 30) {
    current.times.shift();
    for (const controlGroup of current.controlGroups)
      for (const series of [
        ...controlGroup.measuredJoints,
        ...controlGroup.commandedJoints,
        controlGroup.destinationJoints,
        controlGroup.destinationLimited,
        controlGroup.gripperOpening,
      ])
        series.shift();
  }
  return current;
}

export const LiveTelemetry = memo(function LiveTelemetry({
  showTarget,
  showCommanded,
  visible,
}: {
  showTarget: boolean;
  showCommanded: boolean;
  visible: boolean;
}) {
  const [track, setTrack] = useState<StateTrack | null>(null);
  const trackRef = useRef<StateTrack | null>(null);
  const lastSample = useRef(0);
  useEffect(
    () =>
      serverConnection.onState((state) => {
        const now = Date.now() / 1000;
        if (now - lastSample.current < 0.1) return;
        lastSample.current = now;
        trackRef.current = appendState(trackRef.current, state, now);
        setTrack({ ...trackRef.current });
      }),
    [],
  );
  if (!visible) return null;
  if (!track || track.times.length < 2) return <p>Waiting for telemetry.</p>;
  return (
    <JointCharts
      track={track}
      startTime={0}
      currentTime={track.times.at(-1) ?? 0}
      showTarget={showTarget}
      showCommanded={showCommanded}
    />
  );
});
