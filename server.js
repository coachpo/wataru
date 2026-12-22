#!/usr/bin/env node
'use strict';

const { main } = require('./src/server/main.js');

if (require.main === module) main();
