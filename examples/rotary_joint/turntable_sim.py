"""Simulated turntable with a PID controller for the rotary joint example."""

import sys
from contextlib import suppress
from math import copysign
from pathlib import Path

from hebbian_rua.adapters import EffortUnit, JointAdapter, JointState, SimStep
from hebbian_rua.simulator import PlantDisconnected

# Turntable (estimated values)
J = 0.02  # inertia in kg*m^2
b = 0.05  # friction while moving in Nm*s/rad
M_STICK = 0.1  # dry friction in Nm
M_MAX = 1.9  # motor limit in Nm, just below the 2 Nm in turntable.toml
X_MAX = 1.57  # end stops in rad, as in turntable.urdf
DT = 0.001  # time step of the simulation in s

# Motion:       J*a + b*v = M
# With D part:  J*a + (b + Kd)*v = M_PI   (Kd brakes like friction)
Kd = 0.8  # chosen

# Divided by (b + Kd) this is an IT1 plant: Ks / (s * (1 + s*T1))
Ks = 1 / (b + Kd)  # 1.18
T1 = J / (b + Kd)  # 0.0235 s

# Symmetrical optimum: TN = 4*T1, Kp = 1 / (2*Ks*T1)
# Kp is raised by 1.6, found by simulation: no overshoot with the prefilter
TN = 4 * T1  # 0.094 s
Kp = 1.6 / (2 * Ks * T1)  # 28.9
Ki = Kp / TN  # 307


class Turntable:
    def __init__(self) -> None:
        self.w = 0.0  # filtered target in rad
        self.x = 0.0  # angle in rad
        self.v = 0.0  # speed in rad/s
        self.i = 0.0  # integral of the error
        self.M = 0.0  # motor torque in Nm

    def control(self, target: float) -> None:
        """PID controller: target is the angle that RUA asks for."""
        self.w += (target - self.w) / TN * DT  # prefilter (PT1)
        e = self.w - self.x
        u = Kp * e + Ki * self.i - Kd * self.v
        self.M = max(-M_MAX, min(M_MAX, u))
        if u == self.M:  # anti-windup: stop adding at the limit
            self.i += e * DT

    def move(self) -> None:
        """Physics: torque -> speed -> angle."""
        M = self.M - b * self.v
        if self.v == 0 and abs(M) <= M_STICK:
            return  # dry friction holds the table
        M -= copysign(M_STICK, self.v or M)
        v = self.v + M / J * DT
        self.v = 0.0 if v * self.v < 0 else v  # stop before turning back
        self.x += self.v * DT
        if abs(self.x) > X_MAX:  # end stop
            self.x = copysign(X_MAX, self.x)
            self.v = 0.0

    def step(self, command: SimStep) -> JointState:
        """RUA calls this every cycle with a new target."""
        for _ in range(max(1, round(command.seconds / DT))):
            if command.powered:
                self.control(command.positions[0])
            else:  # motor off: only friction acts
                self.M = 0.0
                self.i = 0.0
                self.w = self.x  # start from here when power returns
            self.move()
        return self.state()

    def state(self) -> JointState:
        """What RUA gets back."""
        return JointState(
            positions=[self.x], velocities=[self.v], efforts=[abs(self.M)]
        )


def main() -> None:
    if len(sys.argv) != 2:
        sys.exit("Usage: python turntable_sim.py WORK_DIRECTORY")
    table = Turntable()
    adapter = JointAdapter(
        control_group="turntable",
        joint_names=("rotation",),
        effort_unit=EffortUnit.newton_metres,
    )
    # Runs until RUA disconnects or Ctrl+C
    with suppress(KeyboardInterrupt, PlantDisconnected, ConnectionError):
        adapter.serve_simulation(
            Path(sys.argv[1]), initial=table.state(), step=table.step
        )


if __name__ == "__main__":
    main()
