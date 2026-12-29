import platform
import sys

name = " ".join(sys.argv[1:]) or "nobody"
print(f"Hello {name}, from Python {platform.python_version()} on {platform.system()}")
