"""Run one FMI 2.0 or 3.0 Co-Simulation FMU as an Intersect Run bridged component.

Reads one JSON request per line on standard input and writes one JSON reply
per line on standard output. Requires FMPy and an FMU with a binary for this
platform.

    python fmpy_bridge.py Battery.fmu --id battery [--nanos-per-tick 1000000]
        [--crossing charge:threshold:low ...] [--crossing charge:full:charged:rising ...]

A crossing names a signal, the parameter holding its level, and the Boolean
output the FMU raises once the signal is at or below that level, or at or
above it when `:rising` follows. It needs an
FMI 3.0 FMU with event mode: the FMU stops its step at the crossing and the
bridge reports the output's name as an emitted event.
"""
import argparse
import hashlib
import json
import shutil
import sys

import fmpy
from fmpy.fmi2 import FMU2Slave
from fmpy.fmi3 import FMU3Slave

TYPES = {"Real": "real", "Float64": "real", "Float32": "real", "Integer": "int", "Int32": "int",
         "Int64": "int", "Boolean": "bool"}
BASE = ("kg", "m", "s", "A", "K", "mol", "cd", "rad")


class Fmu:
    def __init__(self, path, instance, nanos_per_tick, crossings=()):
        self.nanos = nanos_per_tick
        self.description = fmpy.read_model_description(path)
        self.version = self.description.fmiVersion.split(".")[0]
        if self.version not in ("2", "3") or self.description.coSimulation is None:
            raise ValueError("expected an FMI 2.0 or 3.0 Co-Simulation FMU")
        self.crossings = []
        for text in crossings:
            parts = text.split(":")
            if len(parts) not in (3, 4) or parts[3:] not in ([], ["rising"]):
                raise ValueError("a crossing is written signal:parameter:indicator, with :rising for one met from below")
            self.crossings.append({"signal": parts[0], "level": parts[1], "indicator": parts[2],
                                   "rising": len(parts) == 4})
        if self.crossings and not (self.version == "3" and self.description.coSimulation.hasEventMode):
            raise ValueError("a crossing needs an FMI 3.0 FMU with event mode")
        units = {unit.name: unit for unit in self.description.unitDefinitions}
        self.variables = {}
        declared = []
        for variable in self.description.modelVariables:
            if variable.causality not in ("input", "output", "parameter"):
                continue
            if variable.type not in TYPES:
                continue
            self.variables[variable.name] = variable
            entry = {
                "name": variable.name,
                "causality": variable.causality,
                "variability": variable.variability or "continuous",
                "type": TYPES[variable.type],
            }
            if entry["variability"] == "tunable":
                entry["variability"] = "fixed"
            if variable.unit:
                unit = {"label": variable.unit}
                base = getattr(units.get(variable.unit), "baseUnit", None)
                if base is not None:
                    exponents = {name: int(getattr(base, name)) for name in BASE if getattr(base, name, 0)}
                    if exponents:
                        unit["base"] = exponents
                    if base.factor != 1.0:
                        unit["factor"] = base.factor
                    if base.offset != 0.0:
                        unit["offset"] = base.offset
                entry["unit"] = unit
            declared.append(entry)
        for crossing in self.crossings:
            for role, causality, kind in (("signal", "output", "real"), ("level", "parameter", "real"),
                                          ("indicator", "output", "bool")):
                found = self.variables.get(crossing[role])
                if found is None or found.causality != causality or TYPES[found.type] != kind:
                    raise ValueError(f"{crossing[role]} is not a {kind} {causality} of the FMU")
        # An FMU that can hand over its whole state can be brought back to an
        # earlier time, which a coordinator needs when another component stops
        # before it.
        self.restorable = bool(getattr(self.description.coSimulation, "canGetAndSetFMUstate", False))
        with open(path, "rb") as file:
            digest = "sha256:" + hashlib.sha256(file.read()).hexdigest()
        self.saved = None
        self.descriptor = {
            "id": instance,
            "kind": f"fmi.cs@{self.version}",
            # The file's own digest: a trace names exactly which FMU ran.
            "digest": digest,
            "capabilities": ["saveState"] if self.restorable else [],
            "time": {"nanosPerTick": nanos_per_tick, "earlyReturn": bool(self.crossings)},
            "variables": declared,
            "events": [
                {"name": crossing["indicator"], "direction": "out",
                 "crossing": {"signal": crossing["signal"], "level": crossing["level"],
                              **({"rising": True} if crossing["rising"] else {})}}
                for crossing in self.crossings
            ],
        }
        self.directory = fmpy.extract(path)
        slave = FMU2Slave if self.version == "2" else FMU3Slave
        self.fmu = slave(
            guid=self.description.guid,
            unzipDirectory=self.directory,
            modelIdentifier=self.description.coSimulation.modelIdentifier,
            instanceName=instance,
        )
        if self.version == "2":
            self.fmu.instantiate()
        else:
            self.fmu.instantiate(eventModeUsed=bool(self.crossings), earlyReturnAllowed=bool(self.crossings))
        self.pending = {}
        self.ticks = 0
        # The FMU's own time. It may stop between ticks, so it is kept apart.
        self.time = 0.0
        self.active = []
        self.ready = False

    def seconds(self, ticks):
        return ticks * self.nanos / 1e9

    def write(self, values, allowed):
        for name, value in values.items():
            variable = self.variables.get(name)
            if variable is None or variable.causality not in allowed:
                raise ValueError(f"{name} cannot be written here")
            kind = TYPES[variable.type]
            value = float(value) if kind == "real" else int(value) if kind == "int" else bool(value)
            getattr(self.fmu, "set" + variable.type)([variable.valueReference], [value])

    def read(self, name):
        variable = self.variables.get(name)
        if variable is None:
            raise ValueError(f"unknown variable {name}")
        value = getattr(self.fmu, "get" + variable.type)([variable.valueReference])[0]
        kind = TYPES[variable.type]
        return float(value) if kind == "real" else int(value) if kind == "int" else bool(value)

    def settle(self):
        for _ in range(100):
            again, terminate, *_ = self.fmu.updateDiscreteStates()
            if terminate:
                raise ValueError("the FMU asked to terminate")
            if not again:
                return
        raise ValueError("the FMU's discrete states did not settle")

    def indicators(self):
        return [self.read(crossing["indicator"]) for crossing in self.crossings]

    def handle(self, request):
        op = request.get("op")
        if op == "describe":
            return {"descriptor": self.descriptor}
        if op == "parameters":
            if self.ready:
                raise ValueError("parameters are fixed once the FMU is initialized")
            self.pending.update(request["values"])
            return {}
        if op == "initialize":
            self.ticks = int(request["start"])
            self.time = self.seconds(self.ticks)
            if self.version == "2":
                self.fmu.setupExperiment(startTime=self.time)
                self.fmu.enterInitializationMode()
            else:
                self.fmu.enterInitializationMode(startTime=self.time)
            self.write(self.pending, ("parameter",))
            self.fmu.exitInitializationMode()
            if self.crossings:
                self.settle()
                self.fmu.enterStepMode()
            self.ready = True
            self.active = self.indicators()
            return {}
        if not self.ready:
            raise ValueError("the FMU is not initialized")
        if op == "set":
            self.write(request["values"], ("input",))
            return {}
        if op == "get":
            return {"values": {name: self.read(name) for name in request["names"]}}
        if op == "deliver":
            return {"applied": False, "reason": "an FMU accepts no events"}
        if op == "step":
            until = int(request["until"])
            if until < self.ticks:
                raise ValueError("cannot step backwards")
            target = self.seconds(until)
            if self.version == "2":
                if until > self.ticks:
                    self.fmu.doStep(currentCommunicationPoint=self.time, communicationStepSize=target - self.time)
                self.ticks, self.time = until, target
                return {"reached": until, "events": [], "reason": "reached"}
            if target <= self.time:
                self.ticks = until
                return {"reached": until, "events": [], "reason": "reached"}
            event, terminate, early, reached = self.fmu.doStep(self.time, target - self.time)
            if terminate or not self.time <= reached <= target + 1e-12 or (not early and abs(reached - target) > 1e-12):
                raise ValueError("the FMU reported invalid progress")
            events = []
            if event:
                self.fmu.enterEventMode()
                self.settle()
                active = self.indicators()
                self.fmu.enterStepMode()
                events = [crossing["indicator"] for crossing, now, before in zip(self.crossings, active, self.active)
                          if now and not before]
                self.active = active
            # Report the nearest tick. The FMU keeps its own time for the next step.
            ticks = min(until, max(self.ticks, round(reached * 1e9 / self.nanos))) if early else until
            self.ticks, self.time = ticks, (reached if early else target)
            return {"reached": ticks, "events": events, "reason": "earlyReturn" if ticks < until else "reached"}
        if op in ("saveState", "restoreState"):
            if not self.restorable:
                raise ValueError("this FMU cannot save its state")
            get, put, free = (
                (self.fmu.getFMUstate, self.fmu.setFMUstate, self.fmu.freeFMUstate)
                if self.version == "2"
                else (self.fmu.getFMUState, self.fmu.setFMUState, self.fmu.freeFMUState)
            )
            if op == "saveState":
                if self.saved is not None:
                    free(self.saved[0])
                # The bridge's own bookkeeping is part of where the FMU is.
                self.saved = (get(), self.ticks, self.time, list(self.active))
            else:
                if self.saved is None:
                    raise ValueError("no state was saved")
                put(self.saved[0])
                _, self.ticks, self.time, active = self.saved
                self.active = list(active)
            return {}
        if op == "terminate":
            self.fmu.terminate()
            self.ready = False
            return {}
        raise ValueError(f"unknown request {op}")

    def close(self):
        try:
            self.fmu.freeInstance()
        finally:
            shutil.rmtree(self.directory, ignore_errors=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("fmu")
    parser.add_argument("--id", required=True)
    parser.add_argument("--nanos-per-tick", type=int, default=1_000_000)
    parser.add_argument("--crossing", action="append", default=[], metavar="SIGNAL:PARAMETER:INDICATOR[:rising]")
    arguments = parser.parse_args()
    try:
        fmu = Fmu(arguments.fmu, arguments.id, arguments.nanos_per_tick, arguments.crossing)
    except Exception as error:  # Report the failure to the first request.
        for _ in sys.stdin:
            print(json.dumps({"error": str(error)}), flush=True)
        return 1
    try:
        for line in sys.stdin:
            try:
                reply = fmu.handle(json.loads(line))
            except Exception as error:
                reply = {"error": str(error)}
            print(json.dumps(reply), flush=True)
            if reply == {} and '"terminate"' in line:
                break
    finally:
        fmu.close()
    return 0


if __name__ == "__main__":
    sys.exit(main())
