.DEFAULT_GOAL := help
NODE ?= node
VERSION ?=
export CAP_VERSION = $(VERSION)

.PHONY: help doctor install clean format lint build dev deploy
help doctor install clean format lint build dev deploy:
	$(NODE) scripts/project.mjs $@
