.DEFAULT_GOAL := help

.PHONY: help build build-release install install-link link uninstall serve start stop restart status logs health drivers spec web-install web-dev web-build web-check fmt test deps-check check clean

help:
	@./manager help

build:
	@./manager build

build-release:
	@./manager build --release

install:
	@./manager install

install-link:
	@./manager install link

link:
	@./manager link

uninstall:
	@./manager uninstall

serve:
	@./manager serve

start:
	@./manager start

stop:
	@./manager stop

restart:
	@./manager restart

status:
	@./manager status

logs:
	@./manager logs

health:
	@./manager health

drivers:
	@./manager drivers

spec:
	@./manager spec

web-install:
	@./manager web-install

web-dev:
	@./manager web-dev

web-build:
	@./manager web-build

web-check:
	@./manager web-check

fmt:
	@./manager fmt

test:
	@./manager test

deps-check:
	@./manager deps-check

check:
	@./manager check

clean:
	@./manager clean
