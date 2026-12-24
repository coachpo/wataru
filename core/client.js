#!/usr/bin/env node
'use strict';

const { main } = require('./src/client/main.js');

if (require.main === module) main();
