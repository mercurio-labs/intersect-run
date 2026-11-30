"""Run one FMI 2.0 Co-Simulation FMU as an Intersect Run bridged component.

Reads one JSON request per line on standard input and writes one JSON reply
per line on standard output. Requires FMPy and an FMU with a binary for this
platform.

    python fmpy_bridge.py Battery.fmu --id battery [--nanos-per-tick 1000000]
"""
import argparse
import json
import shutil
import sys

import fmpy
from fmpy.fmi2 import FMU2Slave

TYPES = {"Real": "real", "Integer": "int", "Boolean": "bool", "String": "string"}
BASE = ("kg", "m", "s", "A", "K", "mol", "cd", "rad")


class Fmu:
    def __init__(self, path, instance, nanos_per_tick):
        self.nanos = nanos_per_tick
        self.description = fmpy.read_model_description(path)
        if self.description.fmiVersion != "2.0" or self.description.coSimulation is None:
            raise ValueError("expected an FMI 2.0 Co-Simulation FMU")
        units = {unit.name: unit for unit in self.description.unitDefinitions}
        self.variables = {}
        declared = []
        for variable in self.description.modelVariables:
            if variable.causality not in ("input", "output", "parameter"):
                continue
            if variable.type not in TYPES or variable.type == "String":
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
        self.descriptor = {
            "id": instance,
            "kind": "fmi.cs@2",
            "digest": None,
            "time": {"nanosPerTick": nanos_per_tick, "earlyReturn": False},
            "variables": declared,
            "events": [],
        }
        self.directory = fmpy.extract(path)
        self.fmu = FMU2Slave(
            guid=self.description.guid,
            unzipDirectory=self.directory,
            modelIdentifier=self.description.coSimulation.modelIdentifier,
            instanceName=instance,
        )
        self.fmu.instantiate()
        self.pending = {}
        self.ticks = 0
        self.ready = False

    def seconds(self, ticks):
        return ticks * self.nanos / 1e9

    def write(self, values, allowed):
        for name, value in values.items():
            variable = self.variables.get(name)
            if variable is None or variable.causality not in allowed:
                raise ValueError(f"{name} cannot be written here")
            reference = [variable.valueReference]
            if variable.type == "Real":
                self.fmu.setReal(reference, [float(value)])
            elif variable.type == "Integer":
                self.fmu.setInteger(reference, [int(value)])
            else:
                self.fmu.setBoolean(reference, [bool(value)])

    def read(self, name):
        variable = self.variables.get(name)
        if variable is None:
            raise ValueError(f"unknown variable {name}")
        reference = [variable.valueReference]
        if variable.type == "Real":
            return self.fmu.getReal(reference)[0]
        if variable.type == "Integer":
            return int(self.fmu.getInteger(reference)[0])
        return bool(self.fmu.getBoolean(reference)[0])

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
            self.fmu.setupExperiment(startTime=self.seconds(self.ticks))
            self.fmu.enterInitializationMode()
            self.write(self.pending, ("parameter",))
            self.fmu.exitInitializationMode()
            self.ready = True
            return {}
        if not self.ready:
            raise ValueError("the FMU is not initialized")
        if op == "set":
            self.write(request["values"], ("input",))
            return {}
        if op == "get":
            return {"values": {name: self.read(name) for name in request["names"]}}
        if op == "deliver":
            return {"applied": False, "reason": "an FMI 2.0 FMU accepts no events"}
        if op == "step":
            until = int(request["until"])
            if until < self.ticks:
                raise ValueError("cannot step backwards")
            if until > self.ticks:
                start = self.seconds(self.ticks)
                self.fmu.doStep(
                    currentCommunicationPoint=start,
                    communicationStepSize=self.seconds(until) - start,
                )
            self.ticks = until
            return {"reached": until, "events": [], "reason": "reached"}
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
    arguments = parser.parse_args()
    try:
        fmu = Fmu(arguments.fmu, arguments.id, arguments.nanos_per_tick)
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
