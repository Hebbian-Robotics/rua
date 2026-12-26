import {
  colorRobot,
  disposeRobotMaterials,
  SceneErrorBoundary,
  setRobotJoints,
  useRobotModel,
} from "@hebbian/so101-model/robot-model";
import { OrbitControls } from "@react-three/drei/core/OrbitControls.js";
import { TransformControls } from "@react-three/drei/core/TransformControls.js";
import { Canvas, useThree } from "@react-three/fiber";
import type { RobotState } from "hebbian-rua";
import {
  type ComponentRef,
  type Ref,
  useCallback,
  useEffect,
  useImperativeHandle,
  useMemo,
  useRef,
  useState,
} from "react";
import * as THREE from "three";
import type { URDFRobot } from "urdf-loader";
import { Button } from "@/components/ui/button.js";
import { intersectsBaseSurface } from "../../base-surface.js";
import type { ViewerColorScheme } from "../settings/preferences.js";

const SO101_JOINTS = [
  "shoulder_pan",
  "shoulder_lift",
  "elbow_flex",
  "wrist_flex",
  "wrist_roll",
];
type Position = [number, number, number];
const CAMERA_UP: Position = [0, 0, 1];
const DEFAULT_CAMERA_POSITION: Position = [0.65, -0.65, 0.55];
const DEFAULT_CAMERA_TARGET: Position = [0.16, 0, 0.14];
type SceneControlGroup = {
  control_group: string;
  basePose: RobotState["control_groups"][number]["base_pose"];
  measuredJoints: (number | null)[];
  commandedJoints?: (number | null)[] | null;
  destinationJoints?: number[] | null;
  destinationLimited?: boolean;
  gripperOpening: number | null;
  gripperAngleRadians?: number;
};
export type SceneProjection = {
  control_group: string;
  joints: number[];
  opening: number;
  withinTolerance: boolean;
  stale: boolean;
};
export type RobotSceneProps = {
  colorScheme: ViewerColorScheme;
  showDetails?: boolean;
  cameraPosition?: Position;
  cameraTarget?: Position;
  jointNames: string[];
  control_groups: SceneControlGroup[];
  showTarget: boolean;
  showCommanded: boolean;
  target: Position | null;
  projection: SceneProjection | null;
  surfaceGuard: RobotState["surface_guard"];
  onTargetChange?: (position: Position) => void;
  onTargetDrag?: (dragging: boolean) => void;
  onProjectionValidityChange?: (valid: boolean) => void;
};

function ControlGroupModels({
  template,
  control_group,
  jointNames,
  showTarget,
  showCommanded,
  projection,
  surfaceGuard,
  onProjectionValidityChange,
}: {
  template: URDFRobot;
  control_group: SceneControlGroup;
  jointNames: string[];
  showTarget: boolean;
  showCommanded: boolean;
  projection: SceneProjection | null;
  surfaceGuard: RobotState["surface_guard"];
  onProjectionValidityChange?: (valid: boolean) => void;
}) {
  const { invalidate } = useThree();
  const lastValidPreview = useRef<{ joints: number[]; opening: number } | null>(
    null,
  );
  const [baseX = 0, baseY = 0, baseZ = 0] =
    control_group.basePose?.position_meters ?? [];
  const baseYaw = control_group.basePose?.yaw_radians ?? 0;
  const models = useMemo(() => {
    const measured = template.clone() as URDFRobot;
    const commanded = template.clone() as URDFRobot;
    const destination = template.clone() as URDFRobot;
    const preview = template.clone() as URDFRobot;
    for (const model of [measured, commanded, destination, preview]) {
      model.position.set(baseX, baseY, baseZ);
      model.rotation.z = baseYaw;
      // WHY: URDFLoader clamps to the URDF's nominal limits and cloning resets
      // ignoreLimits; draw the joints the server reports within the control group's calibrated range.
      for (const joint of Object.values(model.joints))
        joint.ignoreLimits = true;
    }
    commanded.visible = false;
    destination.visible = false;
    preview.visible = false;
    colorRobot(measured, 0xababab, 1);
    colorRobot(commanded, 0x775cc4, 0.28);
    colorRobot(destination, 0x16865a, 0.32);
    colorRobot(preview, 0x087f8c, 0.4);
    return { measured, commanded, destination, preview };
  }, [template, baseX, baseY, baseZ, baseYaw]);

  useEffect(
    () => () => {
      for (const model of Object.values(models)) disposeRobotMaterials(model);
    },
    [models],
  );
  useEffect(() => {
    const measuredAvailable =
      control_group.measuredJoints.length === jointNames.length &&
      control_group.measuredJoints.every((joint) => joint !== null);
    models.measured.visible = measuredAvailable;
    if (measuredAvailable)
      setRobotJoints(
        models.measured,
        jointNames,
        control_group.measuredJoints,
        control_group.gripperOpening,
        control_group.gripperAngleRadians,
      );
    const commanded = control_group.commandedJoints;
    models.commanded.visible = Boolean(
      showCommanded &&
        commanded &&
        commanded.length === jointNames.length &&
        commanded.every((joint) => joint !== null),
    );
    if (models.commanded.visible && commanded)
      setRobotJoints(
        models.commanded,
        jointNames,
        commanded,
        control_group.gripperOpening,
      );
    const destination = control_group.destinationJoints;
    models.destination.visible = Boolean(
      showTarget &&
        destination &&
        destination.length === jointNames.length &&
        destination.every(Number.isFinite),
    );
    if (models.destination.visible && destination)
      setRobotJoints(
        models.destination,
        jointNames,
        destination,
        control_group.gripperOpening,
      );
    invalidate();
  }, [
    control_group,
    jointNames,
    models,
    showTarget,
    showCommanded,
    invalidate,
  ]);

  const jointNamesKey = JSON.stringify(jointNames);
  const surfaceHeight = surfaceGuard?.surface_height_meters;
  const surfaceLeeway = surfaceGuard?.leeway_meters;
  useEffect(() => {
    const names = JSON.parse(jointNamesKey) as string[];
    models.preview.visible =
      projection?.control_group === control_group.control_group &&
      projection.joints.length === names.length &&
      projection.joints.every(Number.isFinite);
    if (!models.preview.visible || !projection) {
      lastValidPreview.current = null;
      invalidate();
      return;
    }
    setRobotJoints(
      models.preview,
      names,
      projection.joints,
      projection.opening,
    );
    const surfaceZ = baseZ + (surfaceHeight ?? 0) - (surfaceLeeway ?? 0);
    const hasSurfaceGuard =
      surfaceHeight !== undefined && surfaceLeeway !== undefined;
    const valid =
      !hasSurfaceGuard || !intersectsBaseSurface(models.preview, surfaceZ);
    if (valid) {
      lastValidPreview.current = {
        joints: [...projection.joints],
        opening: projection.opening,
      };
    } else if (lastValidPreview.current) {
      setRobotJoints(
        models.preview,
        names,
        lastValidPreview.current.joints,
        lastValidPreview.current.opening,
      );
      if (hasSurfaceGuard && intersectsBaseSurface(models.preview, surfaceZ)) {
        lastValidPreview.current = null;
        models.preview.visible = false;
      }
    } else {
      models.preview.visible = false;
    }
    onProjectionValidityChange?.(valid);
    models.preview.traverse((object) => {
      if (
        object instanceof THREE.Mesh &&
        object.material instanceof THREE.MeshStandardMaterial
      )
        object.material.color.setHex(
          projection.stale
            ? 0x808080
            : projection.withinTolerance
              ? 0x087f8c
              : 0xc18b16,
        );
    });
    invalidate();
  }, [
    projection,
    control_group.control_group,
    jointNamesKey,
    models,
    baseZ,
    surfaceHeight,
    surfaceLeeway,
    onProjectionValidityChange,
    invalidate,
  ]);

  return (
    <>
      <primitive object={models.measured} />
      <primitive object={models.commanded} />
      <primitive object={models.destination} />
      <primitive object={models.preview} />
    </>
  );
}

function SceneControls({
  target,
  onTargetChange,
  onTargetDrag,
  resetViewRef,
  cameraPosition = DEFAULT_CAMERA_POSITION,
  cameraTarget = DEFAULT_CAMERA_TARGET,
}: Pick<
  RobotSceneProps,
  | "target"
  | "onTargetChange"
  | "onTargetDrag"
  | "cameraPosition"
  | "cameraTarget"
> & {
  resetViewRef: Ref<() => void>;
}) {
  const { camera, gl, invalidate } = useThree();
  const orbitControls = useRef<ComponentRef<typeof OrbitControls>>(null);
  const [targetMesh, setTargetMesh] = useState<THREE.Mesh | null>(null);
  const dragging = useRef(false);
  const bindTransformControls = useCallback(
    (controls: ComponentRef<typeof TransformControls> | null) => {
      if (!controls) return;
      const canvas = gl.domElement;
      // CONSTRAINT: Drei detaches the target when it unmounts. Dispose the
      // underlying controls too so document listeners cannot outlive the gizmo.
      controls.connect(canvas);
      return () => {
        if (dragging.current) {
          dragging.current = false;
          canvas.style.removeProperty("touch-action");
          if (orbitControls.current) orbitControls.current.enabled = true;
          onTargetDrag?.(false);
        }
        controls.dispose();
      };
    },
    [gl, onTargetDrag],
  );
  const resetView = useCallback(() => {
    camera.position.set(...cameraPosition);
    orbitControls.current?.target.set(...cameraTarget);
    orbitControls.current?.update();
    invalidate();
  }, [camera, cameraPosition, cameraTarget, invalidate]);
  useImperativeHandle(resetViewRef, () => resetView, [resetView]);
  useEffect(resetView, [resetView]);
  return (
    <>
      <OrbitControls
        ref={orbitControls}
        makeDefault
        domElement={gl.domElement}
        enableDamping={false}
        minDistance={0.25}
        maxDistance={6}
      />
      {target && (
        <>
          <mesh ref={setTargetMesh} position={target}>
            <sphereGeometry args={[0.012, 16, 12]} />
            <meshBasicMaterial color={0xc14d31} />
          </mesh>
          {targetMesh && (
            <TransformControls
              ref={bindTransformControls}
              domElement={gl.domElement}
              object={targetMesh}
              mode="translate"
              size={0.7}
              onObjectChange={() =>
                onTargetChange?.(targetMesh.position.toArray())
              }
              onMouseDown={() => {
                dragging.current = true;
                onTargetDrag?.(true);
              }}
              onMouseUp={() => {
                dragging.current = false;
                onTargetDrag?.(false);
              }}
            />
          )}
        </>
      )}
    </>
  );
}

function RobotSceneCanvas(
  props: RobotSceneProps & {
    modelControlGroup: string;
    resetViewRef: Ref<() => void>;
  },
) {
  const { colorScheme, resetViewRef, modelControlGroup } = props;
  const dark = colorScheme === "dark";
  const loaded = useRobotModel(
    `/model/${encodeURIComponent(modelControlGroup)}/robot.urdf`,
  );
  if (loaded === null) return <p>Loading SO-101 model…</p>;
  if (loaded.error !== null) return <p>{loaded.error}</p>;
  const robotModel = loaded.robot;
  return (
    <SceneErrorBoundary>
      <Canvas
        frameloop="demand"
        camera={{ fov: 40, near: 0.01, far: 30, up: CAMERA_UP }}
        role="group"
        aria-label="Interactive robot model: drag to orbit, scroll to zoom"
      >
        <hemisphereLight args={[0xffffff, 0x888888, 1.5]} />
        <directionalLight position={[2, -3, 4]} intensity={1.5} />
        <gridHelper
          args={[2, 20, dark ? 0x707070 : 0xbcb8af, dark ? 0x484848 : 0xdfdcd5]}
          rotation={[Math.PI / 2, 0, 0]}
        />
        <axesHelper args={[0.2]} />
        {props.control_groups.map((control_group) => (
          <ControlGroupModels
            key={control_group.control_group}
            template={robotModel}
            control_group={control_group}
            jointNames={props.jointNames}
            showTarget={props.showTarget}
            showCommanded={props.showCommanded}
            projection={props.projection}
            surfaceGuard={props.surfaceGuard}
            onProjectionValidityChange={props.onProjectionValidityChange}
          />
        ))}
        <SceneControls
          target={props.target}
          onTargetChange={props.onTargetChange}
          onTargetDrag={props.onTargetDrag}
          resetViewRef={resetViewRef}
          cameraPosition={props.cameraPosition}
          cameraTarget={props.cameraTarget}
        />
      </Canvas>
    </SceneErrorBoundary>
  );
}

export function RobotScene(props: RobotSceneProps) {
  const resetViewRef = useRef<(() => void) | null>(null);
  const modelControlGroup = props.control_groups[0]?.control_group;
  const supportedJoints =
    props.jointNames.length === SO101_JOINTS.length &&
    SO101_JOINTS.every((joint, index) => joint === props.jointNames[index]);
  const destinationControlGroups = props.control_groups.filter(
    (control_group) => control_group.destinationJoints,
  );
  return (
    <section className="robot-scene" aria-label="Robot visualization">
      <header>
        <Button variant="outline" onClick={() => resetViewRef.current?.()}>
          Reset view
        </Button>
      </header>
      <div className="robot-scene-canvas">
        {supportedJoints && modelControlGroup !== undefined && (
          <RobotSceneCanvas
            {...props}
            modelControlGroup={modelControlGroup}
            resetViewRef={resetViewRef}
          />
        )}
        {!props.jointNames.length && <p>Waiting for control_group data…</p>}
        {props.jointNames.length > 0 && !supportedJoints && (
          <p>3D assets are available for the SO-101 only.</p>
        )}
      </div>
      {props.showDetails !== false && (
        <>
          {/* WHY: always reserve the note's line so the panel height stays
              constant while destinations appear and disappear. */}
          {props.showTarget && (
            <p className="robot-scene-note robot-scene-destination-note">
              {destinationControlGroups.length > 0
                ? `Destination: ${destinationControlGroups
                    .map(
                      (control_group) =>
                        `${control_group.control_group}${control_group.destinationLimited ? " (limited stop)" : ""}`,
                    )
                    .join(", ")}. Gripper shown at measured opening.`
                : "\u00a0"}
            </p>
          )}
          <details>
            <summary>Scene details</summary>
            <p className="robot-scene-note">
              Gray: measured. Purple: commanded. Green: destination. Teal:
              preview (amber if approximate, gray if stale).
            </p>
            {props.control_groups.map((control_group) => (
              <div key={control_group.control_group}>
                <strong>{control_group.control_group}</strong>
                {control_group.measuredJoints.map((joint, index) => (
                  <span key={props.jointNames[index] ?? index}>
                    {" "}
                    {props.jointNames[index] ?? `J${index + 1}`}:{" "}
                    <span className="robot-scene-joint-value">
                      {joint === null
                        ? "—"
                        : `${THREE.MathUtils.radToDeg(joint).toFixed(1)}°`}
                    </span>
                  </span>
                ))}
              </div>
            ))}
          </details>
        </>
      )}
    </section>
  );
}
