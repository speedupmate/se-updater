<?php
require 'app/bootstrap.php';
$bootstrap = \Magento\Framework\App\Bootstrap::create(BP, $_SERVER);
$objectManager = $bootstrap->getObjectManager();
$cacheManager = $objectManager->get(\Magento\Framework\App\Cache\Manager::class);
// Native setup:upgrade flushes config and then cleans all available types. In the
// skip path, module/config inputs are already proven unchanged, so resolving the
// type list before flushing config avoids an unnecessary config rebuild while
// cleaning the same type set.
$types = $cacheManager->getAvailableTypes();
$cacheManager->flush([\Magento\Framework\App\Cache\Type\Config::TYPE_IDENTIFIER]);
$cacheManager->clean($types);
